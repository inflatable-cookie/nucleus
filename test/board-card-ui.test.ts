import { LEAD_PREVIEW_MAX } from "../shared/schema/leads";
import { projectSchema } from "../shared/schema/projects";
import type { Project } from "../shared/schema/projects";
import { summarizeTask, visibleTaskSummaries } from "../shared/task-view";
import { syncHoldProjection } from "../shared/holds";
import type { LaneView } from "../shared/schema/lanes";
import type { ProjectPlan } from "../shared/schema/plans";
import type { Task } from "../shared/schema/tasks";
import type { TaskSummary } from "../shared/schema/task-view";
import { boardTasks } from "./support/board-tasks";
import { test } from "node:test";
import assert from "node:assert/strict";
import { recentProjectActivity } from "./support/project-activity";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { mount, useNativeStubs, type HostNode } from "./support/render";
import { observeIntersections } from "./support/intersection";
import {
  acrossViews,
  openPlanning,
  openView,
  planningEntry,
} from "./support/inbox";

import { taskStopReasons } from "../shared/task-stop";
import { waitStates } from "../shared/wait-state";

// UI lane step 2 (Tom, 2026-11-07): a board task card says what is happening, what is
// waiting and who or what moves it next; IDs, lanes, profiles and timestamps move to the
// task view. Synthetic rows only; the rendered tree is read through the render helper.
useNativeStubs();
type QueueModule = typeof import("../client/queue");
let queue: QueueModule;
const load = async () => {
  queue = await import("../client/queue");
  return queue;
};

const h = React.createElement;
/** Dark-theme palette: every themed style resolves to one of these tokens. */
const dark = {
  accent: "#1f6feb",
  accentForeground: "#ffffff",
  surface0: "#0d1117",
  surface1: "#161b22",
  surface2: "#30363d",
  border: "#30363d",
  foreground: "#f0f6fc",
  foregroundMuted: "#8b949e",
  statusWarning: "#f0883e",
  statusDanger: "#f85149",
} as const;
const c = dark as never;
const head = "a".repeat(40),
  at = "2026-10-27T00:00:00.000Z";
const LONG_TITLE =
  "Board cards keep the title to two lines when the task title runs well past what a narrow column can show, so the reader still sees where the task starts";
const MERGE = "Merge held by operator: external receipt pending";
const DISPATCH =
  "Dispatch held by operator: planning owes a ruling on the cleared origin";
const fence = (reason: string) => ({
  owner: "operator",
  reason,
  at,
  generation: 1,
  until: null,
});

const repo = { origin: "owner/app", path: "/app" };
const project = {
  key: "app",
  name: "App",
  repositories: [repo],
  primary: repo,
};
const workerProfile = {
  id: "worker",
  name: "Worker",
  provider: "test",
  model: "test/worker",
  notes: "",
  available: true,
  problem: "",
  supportedThinking: [],
};

async function settle(probe: () => boolean) {
  for (let attempt = 0; attempt < 300; attempt++) {
    if (probe()) return;
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  assert.fail("the surface did not settle");
}
const board = (
  tasks: TaskSummary[],
  queuedCounts: Array<{ repoPath: string; count: number }> = [],
) => ({
  revision: 1,
  connected: true,
  hostId: "host",
  paused: false,
  error: "",
  quiet: true,
  activeWorkers: 0,
  unsettled: 0,
  occupiedSlots: 0,
  globalLimit: 32,
  projectLimit: 5,
  tasks,
  queuedCounts,
  profiles: [workerProfile],
  pool: [
    {
      profileId: workerProfile.id,
      enabled: true,
      group: "author",
      weight: "default",
    },
  ],
  availability: [],
  assignments: {},
  recentAssignments: {},
  lanes: [],
  projects: [project],
  prStates: {},
});
const serviceState = {
  state: "running",
  detail: "",
  error: "",
  ready: true,
  paused: false,
  hostId: "host",
};

/** Mounts the board at a narrow (compact) or wide layout. Queries do not retry, so an error settles at once. */
function mountBoard(
  invoke: (method: string, input: unknown) => Promise<unknown>,
  compact = false,
) {
  const surfaceProps = {
    theme: { colors: c },
    host: { id: "host", label: "Host" },
    layout: { compact, platform: "ios" as const },
  };
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  // The cards span the inbox's list views; reads reach every view (support/inbox.ts).
  return acrossViews(
    mount(
      h(QueryClientProvider, {
        client,
        children: h(PluginRpcProvider, {
          invoke,
          children: h(queue.MainSurface as never, surfaceProps),
        }),
      }),
    ),
  );
}

/** The board mounted the way the app mounts it: with the Rust board's invalidator, so the planning reads are the Rust ones. */
function mountRustBoard(
  invoke: (method: string, input: unknown) => Promise<unknown>,
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return acrossViews(
    mount(
      h(QueryClientProvider, {
        client,
        children: h(PluginRpcProvider, {
          invoke,
          children: h(queue.MainSurface as never, {
            theme: { colors: c },
            host: { id: "host", label: "Host" },
            layout: { compact: false, platform: "ios" as const },
            rustBoard: () => undefined,
          }),
        }),
      }),
    ),
  );
}

/** The second project's repository and row, for a queue holding back tasks in two projects. */
const otherRepo = { origin: "owner/other", path: "/other" };
const otherProject = {
  key: "other",
  name: "Other",
  repositories: [otherRepo],
  primary: otherRepo,
};

/**
 * The list's page sentinel, observed for one test (nucleus#1608). `scrollToEnd` scrolls the
 * list's end into view, as a reader does; `fillTall` scrolls until no page is left, as a
 * tall pane does.
 */
function pagingObserver(t: { after(fn: () => void): void }) {
  const io = observeIntersections(t);
  const sentinel = (tree: ReturnType<typeof mountBoard>) =>
    tree.raw.query(/^Show \d+ more /);
  return {
    scrollToEnd: (tree: ReturnType<typeof mountBoard>) =>
      io.enter(sentinel(tree)),
    fillTall(tree: ReturnType<typeof mountBoard>) {
      for (let step = 0; step < 20 && sentinel(tree); step++)
        io.enter(sentinel(tree));
    },
  };
}

/** Board fixtures: one card per state the card renders, from checked task data and board summaries. */
function fixtures(makeTask: ReturnType<typeof boardTasks>) {
  const long = makeTask("long-title", {
    title: LONG_TITLE,
    phase: "working",
    reason: "Worker is editing",
  });
  const held = makeTask("both-holds", {
    phase: "queued",
    reason: "Waiting for dispatch",
    ...syncHoldProjection({ dispatch: fence(DISPATCH), merge: fence(MERGE) }),
  });
  const closing = makeTask("archive-failed", {
    phase: "closing",
    reason: "Closing the workspace",
  });
  const stopped = makeTask("stopped", {
    phase: "needs_attention",
    reason: "Needs a decision",
  });
  const queued = makeTask("waiting-heavy", {
    phase: "queued",
    reason: "Waiting for dispatch",
  });
  const reporting = makeTask("reporting", {
    phase: "working",
    reason: "Worker is editing",
  });
  const empty = makeTask("empty-card", {
    phase: "needs_attention",
    reason: "",
  });
  return {
    long: summarizeTask(long),
    held: summarizeTask(held),
    // The archive failure is attention: the card shows the error, not the attempt count or retry time.
    closing: {
      ...summarizeTask(closing),
      resolution: {
        ...summarizeTask(closing).resolution,
        archiveRetry: {
          workspaceId: "ws-1",
          attempts: 3,
          error: "EBUSY: resource busy",
          nextAttemptAt: at,
        },
      },
    },
    stopped: {
      ...summarizeTask(stopped),
      stop: "attention" as const,
      stopRecord: {
        reason: "operator_needed" as const,
        detail: "Operator decides whether to restart",
        since: at,
        suggestedVerbs: ["restart" as const, "route" as const],
      },
    },
    heavy: {
      ...summarizeTask(queued),
      heavyRun: {
        selector: "npm test",
        state: "queued" as const,
        position: 2,
        submittedAt: at,
        launchedAt: null,
        holder: "milestone QA",
      },
    },
    reporting: {
      ...summarizeTask(reporting),
      headline: "Parser written; tests are next",
    },
    // An attention stop with no reason, no report and no next action: the chips row must not render empty.
    empty: {
      ...summarizeTask(empty),
      stop: "attention" as const,
      waitState: undefined,
    },
    queued: summarizeTask(queued),
  };
}

/** The shared invoke for board reads. */
function invokeWith(
  snapshot: unknown,
  _queuedPage: (input: unknown) => Promise<unknown>,
  leads: unknown[] = [],
  decisions: unknown[] = [],
) {
  return async (method: string, input: unknown) => {
    if (method === "queue.ui-snapshot") return snapshot;
    if (method === "queue.service-state") return serviceState;
    if (method === "queue.detail") return undefined;
    if (method === "task.next") return null;
    if (method === "queue.queued-page")
      throw new Error("retired queue pager was called");
    if (method === "project.qa.list" || method === "host.run.list") return [];
    if (method === "host.run.board")
      return {
        runs: [],
        accounting: { readAt: at, entries: [], complete: true },
      };
    if (method === "lead.board") return { cards: leads, links: [] };
    if (method === "decision.list") return decisions;
    if (
      method === "queue.plans" ||
      method === "papercut.list" ||
      method === "draft.list" ||
      method === "project.owner-candidates"
    )
      return [];
    void input;
    return {};
  };
}

test("a T3Code task row names the host in its accessible label, not on the row", async () => {
  await load();
  const makeTask = boardTasks();
  const { queued } = fixtures(makeTask);
  const pendingUi = mount(
    h(queue.TaskCard as never, {
      task: { ...queued, hostId: "t3code:synthetic-environment" },
      selected: false,
      onPress: () => {},
      c,
      board: true,
    }),
  );
  try {
    assert.doesNotMatch(
      pendingUi.text(),
      /T3Code/,
      "an unbound queued task with hostPending keeps the host chip hidden",
    );
  } finally {
    pendingUi.update(h("View", null));
  }
  const task = {
    ...queued,
    hostId: "t3code:synthetic-environment",
    hostPending: undefined,
  };
  const ui = mount(
    h(queue.TaskCard as never, {
      task,
      selected: false,
      onPress: () => {},
      c,
      board: true,
    }),
  );
  try {
    // The row's project badge marks a T3 project; the host kind is detail (nucleus#1515).
    assert.doesNotMatch(ui.text(), /T3Code/, "the row draws no host chip");
    const label = ui
      .all(/.*/)
      .find((node) =>
        String(node.props.accessibilityLabel ?? "").includes(
          "Action: open task details",
        ),
      )?.props.accessibilityLabel as string;
    assert.match(label, /T3Code/);
    assert.doesNotMatch(
      label,
      /t3code:synthetic-environment/,
      "long host IDs stay in the task view",
    );
  } finally {
    ui.update(h("View", null));
  }
});

test("a queued hold shows its state and keeps the complete reason accessible", async () => {
  await load();
  const makeTask = boardTasks();
  const { held } = fixtures(makeTask);
  const fullReason =
    "The planner needs to record the source ruling. The task can start after that decision.";
  const task = {
    ...held,
    holds: {
      ...(held.holds ?? {}),
      dispatch: {
        ...(held.holds?.dispatch ?? fence(fullReason)),
        reason: fullReason,
      },
    },
  };
  const ui = mount(
    h(queue.TaskCard as never, {
      task,
      selected: false,
      onPress: () => {},
      c,
      board: true,
    }),
  );
  try {
    assert.match(ui.text(), /Dispatch held/);
    assert.doesNotMatch(
      ui.text(),
      /record the source ruling|start after that decision/,
    );
    const label = ui
      .all(/.*/)
      .find((node) =>
        String(node.props.accessibilityLabel ?? "").includes(
          "Full hold reason:",
        ),
      )?.props.accessibilityLabel as string;
    assert.ok(
      label.includes(fullReason),
      "the accessible name retains the unmodified full reason",
    );
  } finally {
    ui.update(h("View", null));
  }
});

test("every task and decision card keeps stored IDs and hashes out of visible and accessible text", async () => {
  await load();
  const makeTask = boardTasks();
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const uuid = "7a3c4bc4-e0db-48bb-9071-4ae6f3a09222";
    const digest =
      "79768fb6010d5f4859798c1040303dff4a9cb3697ad3f773f755480d4a4164a8";
    const rows = [
      makeTask("operator-wait", {
        phase: "blocked",
        reason: "Needs decision",
      }),
      makeTask("escalation-wait", {
        phase: "blocked",
        reason:
          "Waiting with the planner or task owner " +
          uuid +
          ": blocker escalation " +
          digest,
      }),
      makeTask("source-wait", {
        phase: "queued",
        reason: `Waiting for source ${uuid} ${digest}`,
      }),
      makeTask("held-attention", {
        phase: "needs_attention",
        reason: `Merge held by ${uuid}: receipt ${digest}`,
      }),
      makeTask("reason-card", {
        phase: "working",
        reason: `Working on ${uuid}; ref ${digest}`,
      }),
    ];
    const plannerProject = projectSchema.parse({
      ...project,
      planner: { agentId: uuid, setBy: "operator", setAt: at },
    });
    const escalation = rows[1]!;
    rows[1] = {
      ...escalation,
      resolution: {
        ...escalation.resolution,
        stop: {
          reason: "escalated",
          detail: `Waiting with the planner or task owner ${uuid}: blocker escalation ${digest}`,
          since: at,
          suggestedVerbs: [],
        },
      },
    };
    const base = visibleTaskSummaries(rows, [plannerProject]);
    const decision = {
      id: "decision-card",
      version: 1,
      question: `Should we keep ${uuid} at ${digest}?`,
      choices: [
        { label: `Keep ${uuid}`, consequence: `Build ${digest}` },
        { label: `Pause ${uuid}`, consequence: `Wait ${digest}` },
      ],
      recommended: `Keep ${uuid}`,
      details: null,
      context: null,
      options: [],
      recommendation: null,
      overtakenBy: [],
      askedBy: { agentId: "agent-asker", project: null },
      links: { tasks: [], leads: [], papercuts: [] },
      status: "open",
      answer: null,
      withdrawal: null,
      supersededBy: null,
      delivery: null,
      createdAt: at,
      updatedAt: at,
      versions: [],
      stale: false,
      projectKey: "app",
    };
    const cards = [
      {
        ...base[0]!,
        waitState: {
          state: "needs_operator_input" as const,
          owner: "operator",
          nextAction: `Answer ${uuid}`,
          decisionId: uuid,
        },
        reason: `Waiting on ${uuid} ${digest}`,
      },
      {
        ...base[1]!,
        stop: "run" as const,
        stopRecord: {
          reason: "escalated" as const,
          detail: `Waiting with the planner or task owner ${uuid}: blocker escalation ${digest}`,
          since: at,
          suggestedVerbs: [],
        },
      },
      {
        ...base[2]!,
        waitState: {
          state: "needs_source_rights" as const,
          owner: "operator",
          nextAction: `Accept ${digest}`,
        },
      },
      {
        ...base[3]!,
        holdEscalated: true,
        hold: { owner: uuid, reason: `receipt ${uuid} ${digest}`, since: at },
      },
      { ...base[4]!, reason: `Working on ${uuid}; ref ${digest}` },
    ];
    const raw = new RegExp(
      `(?:${uuid}|\\b[0-9a-f]{40}\\b|\\b[0-9a-f]{64}\\b)`,
      "i",
    );
    const decisionTree = mount(
      h(queue.DecisionCard as never, {
        decision,
        selected: false,
        onPress: () => {},
        c,
        board: true,
      }),
    );
    try {
      assert.match(decisionTree.text(), /Should we keep task at details\?/);
      assert.doesNotMatch(decisionTree.text(), raw);
      assert.ok(
        decisionTree
          .all(/.*/)
          .every(
            (node) => !raw.test(String(node.props.accessibilityLabel ?? "")),
          ),
      );
    } finally {
      decisionTree.update(h("View", null));
    }
    const assertPlainCard = (task: TaskSummary) => {
      const card = mount(
        h(queue.TaskCard as never, {
          task,
          selected: false,
          onPress: () => {},
          c,
          board: true,
        }),
      );
      try {
        const text = card
          .ofType("Text")
          .flatMap((node) =>
            node.children.filter(
              (child): child is string => typeof child === "string",
            ),
          );
        assert.equal(
          text.some((value) => raw.test(value)),
          false,
          `visible text leaks from ${task.waitState?.state ?? task.stopRecord?.reason ?? "task"}`,
        );
        const labels = card
          .all(/.*/)
          .map((node) => node.props.accessibilityLabel)
          .filter((value): value is string => typeof value === "string");
        assert.equal(
          labels.some((value) => raw.test(value)),
          false,
          `accessible text leaks from ${task.waitState?.state ?? task.stopRecord?.reason ?? "task"}`,
        );
      } finally {
        card.update(h("View", null));
      }
    };
    for (const card of cards) assertPlainCard(card);
    for (const state of waitStates)
      assertPlainCard({
        ...base[4]!,
        waitState: {
          state,
          owner:
            state === "needs_operator_input" || state === "needs_source_rights"
              ? "operator"
              : "task",
          nextAction: `Resolve ${uuid} ${digest}`,
          ...(state === "needs_operator_input" ? { decisionId: uuid } : {}),
        },
      });
    for (const reason of taskStopReasons)
      assertPlainCard({
        ...base[4]!,
        stop: "run",
        stopRecord: {
          reason,
          detail:
            reason === "held"
              ? `Merge held by ${uuid}: receipt ${digest}`
              : `Waiting with the planner or task owner ${uuid}: blocker escalation ${digest}`,
          since: at,
          suggestedVerbs: [],
        },
      });
    for (const kind of ["dispatch", "merge"] as const)
      assertPlainCard({
        ...base[4]!,
        holds: {
          [kind]: {
            owner: uuid,
            reason: `${kind} hold ${uuid} ${digest}`,
            since: at,
          },
        },
        holdDisplayOwner: "App planner",
      });
  } finally {
    mounted?.update(h("View", null));
  }
});

test("the card drops the repository and phase chips: its meta line is the short number and the hold reason", async () => {
  await load();
  const makeTask = boardTasks();
  const { held } = fixtures(makeTask);
  const ui = mount(
    h(queue.TaskCard as never, {
      task: held,
      selected: false,
      onPress: () => {},
      c,
      board: true,
    }),
  );
  const number = `#${String(held.number).padStart(3, "0")}`;
  assert.ok(
    ui.text().includes(number),
    "the meta line carries the short number",
  );
  assert.doesNotMatch(ui.text(), /\/app/, "no repository path chip on the row");
  assert.match(ui.text(), /Dispatch held/);
});

// Triage (Tom, 2026-11-07): a lead card is a title, a kind, the project and one state line. The
// body preview the read carries stays out of the card; the record holds it.
// The read bounds a preview to LEAD_PREVIEW_MAX characters; the fixture is exactly that long.
const LONG_BODY =
  `What happened ${"the reader stops at the first line. ".repeat(12)}Impact`.slice(
    0,
    LEAD_PREVIEW_MAX,
  );
const LONG_CUT =
  "A papercut whose title runs well past the single line a Triage card can show, so the row stays short and the record carries the rest";
const triageLead = (
  id: string,
  title: string,
  patch: Record<string, unknown> = {},
) => ({
  id,
  title,
  preview: LONG_BODY,
  repositories: [repo],
  lanes: [],
  tags: [],
  papercutArea: null,
  state: "open",
  version: 1,
  check: null,
  approved: false,
  targets: [],
  ...patch,
});
const triagePapercuts = (count: number) =>
  Array.from({ length: count }, (_, index) =>
    triageLead(`cut-${index}`, `Papercut ${index}`, {
      tags: ["papercut"],
    }),
  );

test("a long papercut and a long lead render as three-line rows with a one-line title", async () => {
  await load();
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const leads = [
      triageLead("long-cut", LONG_CUT, {
        tags: ["papercut"],
        papercutArea: "board",
      }),
      triageLead("long-lead", LONG_TITLE, {
        tags: ["idea"],
        check: { ok: true },
      }),
    ];
    mounted = mountBoard(
      invokeWith(board([]), async () => ({ tasks: [], hasMore: false }), leads),
    );
    const tree = mounted;
    await settle(() => Boolean(tree.query(/Checked · awaiting approval/)));
    const text = tree.text();
    assert.ok(
      tree.query(/^Papercut: A papercut whose title runs well past/),
      "the papercut row keeps its full title in its accessible label",
    );
    assert.ok(
      tree.query(/Open · board/),
      "a papercut names its area accessibly",
    );
    assert.ok(
      !text.includes("What happened"),
      "the body passage stays in the record",
    );
    // Each row: the project on line 1 (a single-kind view drops the kind word),
    // the title on its own line, then the status line.
    for (const [title, view, kind, icon, status] of [
      [LONG_CUT, "Papercuts", "Papercut", "Scissors", "Open"],
      [LONG_TITLE, "Leads", "Lead", "Lightbulb", "Checked"],
    ] as const) {
      openView(tree, view);
      const rowNode = tree.raw.query(new RegExp(`^${kind}: `)) as HostNode;
      assert.ok(rowNode, `the ${kind} row is listed on its own view`);
      const rowText = nodeText(rowNode);
      assert.match(
        rowText,
        /^\s*(?:AP\s+)?App\s/,
        "line 1 starts with the project; the single-kind view drops the kind word",
      );
      const lineTexts = (rowNode as HostNode).children.flatMap(function texts(
        node: HostNode | string,
      ): string[] {
        if (typeof node === "string") return [node];
        if (
          node.type === "Text" &&
          node.children.every((child) => typeof child === "string")
        )
          return [node.children.join("")];
        return node.children.flatMap(texts);
      });
      assert.ok(
        !lineTexts.includes(kind),
        "the kind word stays in the accessible label, not the visible row",
      );
      assert.ok(lineTexts.includes("App"), "line 1 still names the project");
      assert.match(
        rowText,
        new RegExp(`${status.replace(" · ", "\\s+· ")}\\s*$`),
        "the status line closes the row",
      );
      assert.ok(
        nodeHas(
          rowNode,
          (child) => child.type === "Icon" && child.props.name === icon,
        ),
        `the ${kind} row draws its kind tile`,
      );
      const lines = tree
        .ofType("Text")
        .filter((node) => node.children.join("") === title)
        .map((node) => node.props.numberOfLines);
      assert.deepEqual(
        lines,
        [1],
        `the title "${title.slice(0, 24)}…" is one line`,
      );
    }
  } finally {
    mounted?.update(h("View", null));
  }
});

test("Papercuts load the next page near the end and keep the real total", async (t) => {
  await load();
  const pager = pagingObserver(t);
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    mounted = mountBoard(
      invokeWith(
        board([]),
        async () => ({ tasks: [], hasMore: false }),
        triagePapercuts(30),
      ),
    );
    const tree = mounted;
    await settle(() => Boolean(tree.query("Papercuts, 30")));
    openView(tree, "Papercuts");
    assert.equal(tree.raw.all(/^(?:Lead|Papercut): Papercut /).length, 25);
    assert.equal(tree.raw.text().includes("…and 5 more"), false);
    pager.scrollToEnd(tree);
    assert.equal(tree.raw.all(/^(?:Lead|Papercut): Papercut /).length, 30);
    assert.ok(tree.query("Papercuts, 30"), "the header keeps the real total");
  } finally {
    mounted?.update(h("View", null));
  }
});

test("Leads load the next page near the end and keep the real total", async (t) => {
  await load();
  const pager = pagingObserver(t);
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const leads = Array.from({ length: 30 }, (_, index) =>
      triageLead(`idea-${index}`, `Idea ${index}`, { tags: ["idea"] }),
    );
    mounted = mountBoard(
      invokeWith(board([]), async () => ({ tasks: [], hasMore: false }), leads),
    );
    const tree = mounted;
    await settle(() => Boolean(tree.query("Leads, 30")));
    openView(tree, "Leads");
    assert.equal(tree.raw.all(/^(?:Lead|Papercut): Idea /).length, 25);
    assert.equal(tree.raw.text().includes("…and 5 more"), false);
    pager.scrollToEnd(tree);
    assert.equal(tree.raw.all(/^(?:Lead|Papercut): Idea /).length, 30);
    assert.ok(tree.query("Leads, 30"), "the header keeps the real total");
  } finally {
    mounted?.update(h("View", null));
  }
});

test("Leads fill a tall pane, and changing the tag or view resets the page", async (t) => {
  await load();
  const pager = pagingObserver(t);
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const leads = [
      ...Array.from({ length: 30 }, (_, index) =>
        triageLead(`idea-${index}`, `Idea ${index}`, { tags: ["idea"] }),
      ),
      ...Array.from({ length: 30 }, (_, index) =>
        triageLead(`research-${index}`, `Research ${index}`, {
          tags: ["research"],
        }),
      ),
    ];
    mounted = mountBoard(
      invokeWith(board([]), async () => ({ tasks: [], hasMore: false }), leads),
    );
    const tree = mounted;
    await settle(() => Boolean(tree.query("Leads, 60")));
    openView(tree, "Leads");
    assert.equal(
      tree.raw.all(/^(?:Lead|Papercut): /).length,
      25,
      "the Leads list starts at one page",
    );
    // A tall pane reads the end as it comes into view, page after page.
    pager.fillTall(tree);
    assert.equal(tree.raw.all(/^(?:Lead|Papercut): /).length, 60);
    tree.press("Filter leads by tag, All tags (60)");
    tree.press("Filter leads by tag: idea (30)");
    await settle(() => tree.raw.all(/^(?:Lead|Papercut): Idea /).length === 25);
    assert.equal(tree.raw.all(/^(?:Lead|Papercut): Idea /).length, 25);
    openView(tree, "Papercuts");
    openView(tree, "Leads");
    assert.equal(
      tree.raw.all(/^(?:Lead|Papercut): Idea /).length,
      25,
      "switching away and back starts the Leads list at one page",
    );
  } finally {
    mounted?.update(h("View", null));
  }
});

test("switching views at a tall viewport fills a short list without a new layout", async (t) => {
  await load();
  const pager = pagingObserver(t);
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const leads = [
      ...triagePapercuts(10),
      ...Array.from({ length: 30 }, (_, index) =>
        triageLead(`idea-${index}`, `Idea ${index}`, { tags: ["idea"] }),
      ),
    ];
    mounted = mountBoard(
      invokeWith(board([]), async () => ({ tasks: [], hasMore: false }), leads),
    );
    const tree = mounted;
    await settle(() => Boolean(tree.query("Leads, 30")));
    // A tall pane measured on Papercuts: the whole short list fits at once.
    openView(tree, "Papercuts");
    assert.equal(tree.raw.all(/^(?:Lead|Papercut): Papercut /).length, 10);
    // The Leads list starts at one page; its sentinel, once in view, reads the rest.
    openView(tree, "Leads");
    assert.equal(tree.raw.all(/^(?:Lead|Papercut): Idea /).length, 25);
    pager.fillTall(tree);
    assert.equal(
      tree.raw.all(/^(?:Lead|Papercut): Idea /).length,
      30,
      "a short list fills on its page sentinel",
    );
  } finally {
    mounted?.update(h("View", null));
  }
});

test("the Leads tag filter sits in the list header row, beside the title and the item count", async () => {
  await load();
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const leads = [
      triageLead("idea-one", "Idea one", { tags: ["idea"] }),
      triageLead("idea-two", "Idea two", { tags: ["idea"] }),
    ];
    mounted = mountBoard(
      invokeWith(board([]), async () => ({ tasks: [], hasMore: false }), leads),
    );
    const tree = mounted;
    await settle(() => Boolean(tree.query("Leads, 2")));
    openView(tree, "Leads");
    const contains = (
      node: HostNode | string,
      match: (candidate: HostNode) => boolean,
    ): boolean =>
      typeof node !== "string" &&
      (match(node) || node.children.some((child) => contains(child, match)));
    const labelled = (prefix: string) => (candidate: HostNode) =>
      String(candidate.props.accessibilityLabel ?? "").startsWith(prefix);
    const texted = (value: string) => (candidate: HostNode) =>
      candidate.type === "Text" && candidate.children.join("") === value;
    // The header row lists the title as its own child, and the item count and the filter
    // sit inside that same row (the count and filter share one child group). A filter on a
    // row of its own below the title fails: the title row would not hold it.
    const titleChild = (row: HostNode) =>
      row.children.some(
        (child) => typeof child !== "string" && texted("Leads")(child),
      );
    const headerRow = tree.raw
      .ofType("View")
      .map((view) => view as unknown as HostNode)
      .find(
        (row) =>
          titleChild(row) &&
          contains(row, texted("2 items")) &&
          contains(row, labelled("Filter leads by tag, All tags (2)")) &&
          !contains(row, labelled("Lead: ")),
      );
    assert.ok(
      headerRow,
      "one row holds the Leads title, the 2 items count and the tag filter, with no card in it",
    );
  } finally {
    mounted?.update(h("View", null));
  }
});

test("the Leads tag filter narrows the list; papercuts have no filter and the menu count stays the inbox total", async () => {
  await load();
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const leads = [
      ...triagePapercuts(10),
      triageLead("idea-lead", "Idea lead", { tags: ["idea"] }),
      triageLead("plain-lead", "Plain lead", { tags: ["research"] }),
    ];
    mounted = mountBoard(
      invokeWith(board([]), async () => ({ tasks: [], hasMore: false }), leads),
    );
    const tree = mounted;
    await settle(() => Boolean(tree.query("Leads, 2")));
    openView(tree, "Leads");
    // The reserved papercut tag is not offered: papercuts are their own list (Tom, 2026-11-21).
    tree.press("Filter leads by tag, All tags (2)");
    assert.equal(tree.query("Filter leads by tag: Papercut (10)"), undefined);
    tree.press("Filter leads by tag: idea (1)");
    await settle(() =>
      Boolean(tree.query(/^(?:Lead|Papercut): Idea lead, Status: /)),
    );
    assert.equal(
      tree.all(/^(?:Lead|Papercut): (Papercut|Plain)/).length,
      0,
      "the idea tag narrows the leads to the idea lead",
    );
    assert.ok(tree.query("Leads, 2"), "the menu count ignores the list filter");
    // Papercuts keep every card, with no filter header (Tom, 2026-11-21).
    openView(tree, "Papercuts");
    assert.equal(
      tree.raw.query(/^Filter leads by tag/),
      undefined,
      "the papercut list has no tag filter",
    );
    assert.ok(
      tree.query("Papercuts, 10"),
      "the papercut total is unaffected by the Leads filter",
    );
    assert.equal(
      tree.all(/^(?:Lead|Papercut): Papercut /).length,
      10,
      "ten papercuts fit on the one page of twenty-five",
    );
  } finally {
    mounted?.update(h("View", null));
  }
});

test("the Leads tag survives view changes while triage pages reset", async (t) => {
  await load();
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const leads = [
      ...triagePapercuts(10),
      triageLead("idea-lead", "Idea lead", { tags: ["idea"] }),
      triageLead("plain-lead", "Plain lead", { tags: ["research"] }),
    ];
    mounted = mountBoard(invokeWith(board([]), async () => ({}), leads));
    const tree = mounted;
    await settle(() => Boolean(tree.query("Papercuts, 10")));
    openView(tree, "Papercuts");
    assert.equal(tree.raw.all(/^(?:Lead|Papercut): Papercut /).length, 10);
    openPlanning(tree);
    // Switching back to Papercuts starts at its first page.
    openView(tree, "Papercuts");
    assert.equal(
      tree.raw.all(/^(?:Lead|Papercut): Papercut /).length,
      10,
      "the Papercuts page resets on a view change",
    );
    // The Leads filter is kept too.
    openView(tree, "Leads");
    tree.press("Filter leads by tag, All tags (2)");
    tree.press("Filter leads by tag: idea (1)");
    await settle(() => tree.raw.all(/^(?:Lead|Papercut): Plain /).length === 0);
    openPlanning(tree);
    await settle(() => !tree.raw.query("Leads list"));
    openView(tree, "Leads");
    await settle(() => Boolean(tree.raw.query("Leads list")));
    assert.ok(
      tree.raw.query("Filter leads by tag, idea (1)"),
      "the Leads tag filter is kept",
    );
  } finally {
    mounted?.update(h("View", null));
  }
});

test("a Triage card names its project, not its repository, when the two are named differently", async () => {
  await load();
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    // The project is "Board Surface"; its repository is owner/app, so the directory name "app" must not show.
    const named = { ...project, name: "Board Surface" };
    const snapshot = { ...board([]), projects: [named] };
    mounted = mountBoard(
      invokeWith(snapshot, async () => ({ tasks: [], hasMore: false }), [
        triageLead("named-lead", "Named lead", { tags: ["idea"] }),
      ]),
    );
    const tree = mounted;
    await settle(() =>
      Boolean(tree.query(/^(?:Lead|Papercut): Named lead, Status: /)),
    );
    const eyebrows = tree
      .ofType("Text")
      .map((node) => node.children.join(""))
      .filter((text) => text === "Board Surface" || text === "app");
    assert.deepEqual(
      eyebrows,
      ["Board Surface"],
      "the card shows the project name and no repository name",
    );
  } finally {
    mounted?.update(h("View", null));
  }
});

// Tom, 2026-11-21: the inbox list keeps the coloured T3 project badges on task cards.

// nucleus#1511: the inbox board's post-roll fixes. Each one is measured on the real board
// render, at the layouts it affects.

/** A node's whole visible text, and whether it holds a node a predicate matches. */
const nodeText = (node: HostNode | string): string =>
  typeof node === "string" ? node : node.children.map(nodeText).join(" ");
/**
 * The row frame around a row's press target (nucleus#1528): the sidebar-style
 * highlight around the task button and, beside it, the row's flags and
 * controls, which sit outside the button.
 */
const rowFrame = (
  tree: { ofType(type: string): HostNode[] },
  label: RegExp,
): HostNode | undefined =>
  tree
    .ofType("View")
    .find(
      (node) =>
        node.props.style?.borderRadius === 8 &&
        node.props.style?.marginHorizontal === 8 &&
        node.children.some(
          (child) =>
            typeof child !== "string" &&
            child.type === "Pressable" &&
            label.test(String(child.props.accessibilityLabel ?? "")),
        ),
    );
const nodeHas = (
  node: HostNode | string,
  match: (node: HostNode) => boolean,
): boolean =>
  typeof node === "string"
    ? false
    : match(node) || node.children.some((child) => nodeHas(child, match));

test("single-kind views drop the kind word from line 1; mixed lists keep it", async () => {
  await load();
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const leads = [
      triageLead("idea-lead", "Idea lead", { tags: ["idea"] }),
      triageLead("tiny-cut", "Tiny papercut", { tags: ["papercut"] }),
    ];
    mounted = mountBoard(
      invokeWith(board([]), async () => ({ tasks: [], hasMore: false }), leads),
    );
    const tree = mounted;
    await settle(() => Boolean(tree.query(/^Lead: Idea lead, Status: /)));
    openView(tree, "Leads");
    const card = tree.raw.query(/^Lead: Idea lead, Status: /) as HostNode;
    assert.ok(card, "the lead row is listed");
    assert.equal(
      nodeText(card).match(/\bLead\b/g)?.length,
      undefined,
      "the Leads view drops the kind word; the label keeps it",
    );
    assert.match(
      nodeText(card),
      /^\s*(?:AP\s+)?App\s/,
      "line 1 starts with the project",
    );
    openView(tree, "Papercuts");
    const cut = tree.raw.query(
      /^Papercut: Tiny papercut, Status: /,
    ) as HostNode;
    assert.ok(cut, "the papercut row is listed");
    assert.equal(nodeText(cut).match(/\bPapercut\b/g)?.length, undefined);
    // A list that mixes kinds keeps the kind word: the shared row defaults to showing it.
    const mixed = mount(
      h(queue.TriageLeadCard as never, {
        lead: leads[0],
        c,
        selected: false,
        onSelectLead: () => {},
        onSelectPapercut: () => {},
      }),
    );
    try {
      assert.ok(
        mixed.ofType("Text").some((node) => node.children.join("") === "Lead"),
        "a mixed list keeps the kind word on line 1",
      );
      const bare = mount(
        h(queue.TriageLeadCard as never, {
          lead: leads[0],
          c,
          selected: false,
          onSelectLead: () => {},
          onSelectPapercut: () => {},
          showKindWord: false,
        }),
      );
      try {
        assert.ok(
          !bare
            .ofType("Text")
            .some((node) => node.children.join("") === "Lead"),
          "a single-kind list drops it",
        );
      } finally {
        bare.update(h("View", null));
      }
    } finally {
      mixed.update(h("View", null));
    }
  } finally {
    mounted?.update(h("View", null));
  }
});

test("a resumed-thread count never adds a header pill", async () => {
  const { headerStatePills } = await import("../client/board/header");
  const state = {
    connected: true,
    paused: false,
    quiet: true,
    dispatchHeld: false,
    stoppedThreads: 0,
    resumedThreads: 3,
    operationBacklog: 0,
  };
  assert.deepEqual(
    headerStatePills(state as never),
    [],
    "the resumed count survives a restart with nothing to act on, so it earns no pill",
  );
  assert.deepEqual(
    headerStatePills({ ...state, stoppedThreads: 2 } as never).map(
      (pill) => pill.label,
    ),
    ["2 waiting to resume"],
    "stopped threads keep their pill",
  );
});

// nucleus#1515 (Tom, 2026-11-21): every card is the same three-line row — the kind tile,
// line 1 (reference or kind, project, age), the title, one status line — with flags only
// for exceptions and buttons only where the row is the action.

test("lead-only and papercut-only repositories render T3 project badges on the board and keep folders on non-T3 boards", async () => {
  await load();
  let t3Mounted: ReturnType<typeof mountBoard> | undefined;
  let plainMounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const named = { ...project, name: "Biock Aase" };
    const leads = [
      triageLead("lead-only", "Lead without tasks", { tags: ["idea"] }),
      triageLead("cut-only", "Papercut without tasks", {
        tags: ["papercut"],
        papercutArea: "board",
      }),
    ];
    const rpcFor =
      (snapshot: ReturnType<typeof board>) =>
      async (method: string, input: unknown) => {
        if (method === "queue.ui-snapshot") return snapshot;
        if (method === "lead.board") return { cards: leads, links: [] };
        if (method === "decision.list") return [];
        if (method === "plans") return [];
        if (method === "queue.service-state") return serviceState;
        return { tasks: [], hasMore: false };
      };
    const t3Snapshot = {
      ...board([]),
      projects: [named],
      repositoryBadges: {
        [repo.path]: { monogram: "BA", color: "fuchsia" as const },
      },
    };
    t3Mounted = mountBoard(rpcFor(t3Snapshot));
    await settle(() =>
      Boolean(
        t3Mounted?.query(/^(?:Lead|Papercut): Lead without tasks, Status: /),
      ),
    );
    /** Badge text nodes on the Leads and Papercuts lists: the lead card and the papercut card. */
    const tabMonograms = (mounted: ReturnType<typeof mountBoard>) => {
      openView(mounted, "Leads");
      const found = mounted
        .ofType("Text")
        .filter((node) => node.children.join("") === "BA");
      openView(mounted, "Papercuts");
      found.push(
        ...mounted
          .ofType("Text")
          .filter((node) => node.children.join("") === "BA"),
      );
      openView(mounted, "Leads");
      return found;
    };
    const monograms = tabMonograms(t3Mounted);
    assert.equal(
      monograms.length,
      2,
      "both lead and papercut cards render the T3 badge with no tasks on the board",
    );
    for (const node of monograms) {
      assert.equal(node.props.style.color, "rgb(237, 106, 255)");
      assert.equal(
        node.props.style.backgroundColor,
        "rgba(237, 106, 255, 0.14)",
      );
    }
    assert.match(t3Mounted.text(), /Biock Aase/);
    assert.match(t3Mounted.text(), /Lead/);
    assert.match(t3Mounted.text(), /Papercut/);
    const cardFolderCount = (mounted: ReturnType<typeof mountBoard>) => {
      const count = (node: HostNode | string): number =>
        typeof node === "string"
          ? 0
          : (node.type === "Icon" && node.props.name === "Folder" ? 1 : 0) +
            node.children.reduce((sum, child) => sum + count(child), 0);
      const tabCards = () =>
        mounted.raw
          .all(/^(?:Lead|Papercut): /)
          .reduce((sum, card) => sum + count(card), 0);
      openView(mounted, "Leads");
      let total = tabCards();
      openView(mounted, "Papercuts");
      total += tabCards();
      openView(mounted, "Leads");
      return total;
    };
    assert.equal(cardFolderCount(t3Mounted), 0);

    const plainSnapshot = { ...board([]), projects: [named] };
    plainMounted = mountBoard(rpcFor(plainSnapshot));
    await settle(() =>
      Boolean(
        plainMounted?.query(/^(?:Lead|Papercut): Lead without tasks, Status: /),
      ),
    );
    assert.equal(
      tabMonograms(plainMounted).length,
      2,
      "a keyed card with no T3 badge renders a generated monogram on the Rust board",
    );
    assert.equal(
      cardFolderCount(plainMounted),
      0,
      "a card whose project is on the board renders no folder",
    );
  } finally {
    t3Mounted?.update(h("View", null));
    plainMounted?.update(h("View", null));
  }
});

test("Planning lists its projects as inbox rows, grouped, with the selected surface on the open one", async () => {
  await load();
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    const second = {
      key: "second",
      name: "Second",
      repositories: [{ origin: "owner/second", path: "/second" }],
      primary: { origin: "owner/second", path: "/second" },
    };
    const sleepy = {
      key: "sleepy",
      name: "Sleepy",
      repositories: [{ origin: "owner/sleepy", path: "/sleepy" }],
      primary: { origin: "owner/sleepy", path: "/sleepy" },
    };
    const plan = (name: string, projectKey: string) => ({
      project: projectKey,
      version: 1,
      author: "planner-agent",
      createdAt: at,
      entries: [{ lane: name, note: "", horizon: "now", doneWhen: "It ships" }],
      savedEntries: [
        { lane: name, note: "", horizon: "now", doneWhen: "It ships" },
      ],
      laneViews: [
        {
          id: `lane-${name}`,
          key: name,
          title: name,
          aim: `Ship ${name}.`,
          status: "active",
          note: "",
          repositories: [
            { origin: `owner/${projectKey}`, path: `/${projectKey}` },
          ],
          createdAt: at,
          updatedAt: at,
          closedAt: null,
          liveByPhase: {},
          liveByRepository: {},
          terminalCount: 0,
          lastActivityAt: null,
          recentOutcomes: [],
        },
      ],
    });
    // Store-wide activity keeps two projects out of Planning's Dormant group; the
    // third has none and lists under it (nucleus#1511's gutter check).
    const snapshot = {
      ...board([]),
      projects: [project, second, sleepy],
      projectActivity: recentProjectActivity([project, second]),
    };
    mounted = mountRustBoard(async (method: string) => {
      if (method === "queue.ui-snapshot") return snapshot;
      if (method === "projects") return snapshot.projects;
      if (method === "rust.planning-projects")
        return { projects: snapshot.projects, canEditSettings: true };
      if (method === "queue.service-state") return serviceState;
      if (method === "queue.detail") return undefined;
      if (method === "task.next") return null;
      if (method === "queue.plans")
        return [plan("lane-a", "app"), plan("lane-b", "second")];
      if (method === "project.qa.list" || method === "host.run.list") return [];
      if (method === "host.run.board")
        return {
          runs: [],
          accounting: { readAt: at, entries: [], complete: true },
        };
      if (method === "lead.board") return { cards: [], links: [] };
      return [];
    });
    const tree = mounted;
    await settle(
      () =>
        Boolean(tree.raw.query("Nucleus header controls")) &&
        Boolean(tree.raw.query(planningEntry)),
    );
    openPlanning(tree);
    await settle(() => Boolean(tree.raw.query("Project row Second")));
    // nucleus#1531: inbox rows with no divider or card frame; the open row takes the selected surface.
    const row = (name: string) => tree.raw.get(`Project row ${name}`);
    const style = (name: string) =>
      row(name).props.style as {
        borderWidth?: number;
        borderBottomWidth?: number;
        backgroundColor?: string;
      };
    assert.equal(
      style("App").borderWidth,
      undefined,
      "no card border inside the list pane",
    );
    assert.equal(
      style("App").borderBottomWidth,
      undefined,
      "no divider between rows",
    );
    assert.equal(
      row("App").props.accessibilityState.selected,
      true,
      "the first active project opens beside the list",
    );
    // nucleus#1540: selection is the selected-role wash over the row's own fill.
    const { selectedSurface } = await import("../client/design");
    const wash = (name: string) =>
      row(name).children.find(
        (child): child is HostNode =>
          typeof child !== "string" &&
          child.props.pointerEvents === "none" &&
          child.props.style?.position === "absolute",
      )?.props.style.backgroundColor;
    assert.equal(wash("App"), selectedSurface(dark as never));
    assert.equal(
      style("Second").backgroundColor,
      "transparent",
      "a closed row has no background at rest",
    );
    assert.equal(wash("Second"), undefined, "and no wash");
    tree.raw.press("Project row Second");
    await settle(
      () => row("Second").props.accessibilityState.selected === true,
    );
    assert.equal(wash("Second"), selectedSurface(dark as never));
    assert.ok(tree.raw.query("Plan for Second"));
    // The project with no recent activity lists under Dormant.
    assert.ok(
      tree.raw.query("Dormant projects"),
      "the dormant project is grouped",
    );
    assert.ok(
      nodeHas(
        tree.raw.get("Dormant projects"),
        (child) => child.props.accessibilityLabel === "Project row Sleepy",
      ),
    );
  } finally {
    mounted?.update(h("View", null));
  }
});

test("lead and decision rows keep failed rechecks, project badges, and ages", async () => {
  await load();
  const makeTask = boardTasks();
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    // Sixteen matched projects: line 1 draws two marks and a count, never sixteen.
    const many = Array.from({ length: 16 }, (_, index) => ({
      origin: `owner/proj-${index}`,
      path: `/proj-${index}`,
    }));
    const leads = [
      {
        ...triageLead("wide", "Spans many projects", {
          tags: ["idea"],
          repositories: many,
        }),
        createdAt: at,
      },
      {
        ...triageLead("rechecked", "Rechecked lead", {
          tags: ["idea"],
          check: { ok: false },
          approved: true,
        }),
        createdAt: at,
      },
    ];
    const decision = {
      id: "decision-badged",
      version: 1,
      question: "Which repo hosts the badge?",
      choices: [
        { label: "This one", consequence: "" },
        { label: "Another", consequence: "" },
      ],
      recommended: "This one",
      details: null,
      context: null,
      options: [],
      recommendation: null,
      overtakenBy: [],
      askedBy: { agentId: "agent-asker", project: repo },
      askerLabel: "the App planner",
      links: { tasks: [], leads: [], papercuts: [] },
      status: "open",
      answer: null,
      withdrawal: null,
      supersededBy: null,
      delivery: null,
      createdAt: at,
      updatedAt: at,
      versions: [],
      stale: false,
      projectKey: "app",
    };
    const snapshot = {
      ...board([]),
      revision: 1516,
      repositoryBadges: {
        [repo.path]: { monogram: "AP", color: "fuchsia" as const },
        ...Object.fromEntries(
          many.map((item, index) => [
            item.path,
            { monogram: `P${index}`, color: "amber" as const },
          ]),
        ),
      },
    };
    mounted = mountBoard(
      invokeWith(snapshot, async () => ({ tasks: [], hasMore: false }), leads, [
        decision,
      ]),
    );
    const tree = mounted;
    await settle(() =>
      Boolean(tree.query(/^Decision: Which repo hosts the badge\?/)),
    );

    // A failed recheck wins over a retained approval; the lead row carries its age and full status.
    const lead = tree.query(/^Lead: Rechecked lead,/) as HostNode;
    assert.equal(
      lead.props.accessibilityLabel,
      "Lead: Rechecked lead, Status: Checks failed · brief needs revising",
    );
    assert.match(
      nodeText(lead),
      /^\s*AP\s+App\s+\d+d ago\s+Rechecked lead\s+Checks failed\s*$/,
    );

    // A decision from a T3-matched repository draws that project's badge.
    const asked = tree.query(
      /^Decision: Which repo hosts the badge\?/,
    ) as HostNode;
    assert.ok(
      nodeHas(
        asked,
        (child) => child.type === "Text" && child.children.join("") === "AP",
      ),
      "the decision's asking repository shows its T3 badge",
    );

    // The decision's three lines name its project, question and status.
    assert.match(
      nodeText(asked),
      /^\s*Decision\s+AP\s+App\s+\d+d ago\s+Which repo hosts the badge\?\s+Your answer/,
    );

    // Many projects stay inside line 1: two marks, a count, and the age keeps its place,
    // at the board's measured narrow layout (390 points, below the 720 breakpoint).
    openView(tree.raw, "Leads");
    const pane = tree.raw
      .ofType("View")
      .find((node) => typeof node.props.onLayout === "function");
    assert.ok(pane, "the board measures its pane");
    pane!.props.onLayout({ nativeEvent: { layout: { width: 390 } } });
    assert.ok(
      tree.raw.query("Open the board menu"),
      "the board is in its narrow layout",
    );
    const wide = tree.raw.query(/^Lead: Spans many projects,/) as HostNode;
    const marks = (node: HostNode): number =>
      (node.type === "Text" && /^P\d+$/.test(node.children.join("")) ? 1 : 0) +
      node.children.reduce(
        (sum, child) => sum + (typeof child === "string" ? 0 : marks(child)),
        0,
      );
    assert.equal(
      marks(wide),
      2,
      `two project marks are drawn: ${nodeText(wide)}`,
    );
    assert.match(
      nodeText(wide),
      /proj-1\s+\+14\s+\d+d ago\s+Spans many projects/,
    );
    const group = (node: HostNode): HostNode | undefined =>
      node.type === "View" && node.props.style?.overflow === "hidden"
        ? node
        : node.children
            .filter((child): child is HostNode => typeof child !== "string")
            .map(group)
            .find(Boolean);
    const projectGroup = group(wide);
    assert.ok(projectGroup, "the project group is one bounded unit");
    assert.equal(projectGroup!.props.style.flexShrink, 1);
    assert.equal(projectGroup!.props.style.minWidth, 0);
  } finally {
    mounted?.update(h("View", null));
  }
});

test("the narrow header keeps the title, and its project selector becomes an icon that keeps the selection", async () => {
  await load();
  let mounted: ReturnType<typeof mountBoard> | undefined;
  try {
    mounted = mountBoard(
      invokeWith(board([]), async () => ({ tasks: [], hasMore: false })),
    );
    const tree = mounted;
    await settle(() => Boolean(tree.raw.query(/^Projects, /)));
    // The board measures its own pane; 390 points is below the 720-point breakpoint.
    const measured = tree.raw
      .ofType("View")
      .find((node) => typeof node.props.onLayout === "function");
    assert.ok(measured, "the board measures its pane");
    measured!.props.onLayout({ nativeEvent: { layout: { width: 390 } } });

    assert.ok(
      tree.raw.query("Open the board menu"),
      "the menu button stays reachable",
    );
    assert.ok(
      tree.raw
        .ofType("Text")
        .some((node) => node.children.join("") === "Nucleus"),
      "the title stays visible",
    );
    const trigger = tree.raw.query(/^Projects, /);
    assert.ok(trigger, "the selector keeps its accessible label");
    assert.match(
      String(trigger!.props.accessibilityLabel),
      /^Projects, All projects$/,
      "and the label still names the selection",
    );
    assert.equal(
      nodeText(trigger as HostNode).trim(),
      "",
      "the selector shows its icon alone, so the row fits",
    );

    tree.raw.press(/^Projects, /);
    assert.ok(tree.raw.query("Project selector"), "the picker opens");
    tree.raw.press("Close project selector");
  } finally {
    mounted?.update(h("View", null));
  }
});
