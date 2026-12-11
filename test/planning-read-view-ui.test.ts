import { rustOrderRows } from "./support/rust-order-fixture";
import { waitForLabel } from "./support/fixtures";
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { createRustBoardTransport } from "../client/web/rust-board";
import { rustSurfaceProps } from "./support/rust-surface";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { mount, required, installNativeStubs, type HostNode } from "./support/render";
import { planningFixture } from "./support/planning-fixture";
import { planningEntry } from "./support/inbox";
import type { BoardTheme } from "../client/shell/types";
import { itemGet, plans } from "../shared/board-contracts";
import { rustPlanningProjects } from "../client/rust-contracts";
import type { ProjectBadge } from "../shared/t3/project-badge";

/**
 * nucleus#1531: Planning reads projects, lanes, plans, tasks and leads from
 * fixture RPC responses. Wide has separate panes. Medium drills into the
 * roadmap and opens the lane page in the modal.
 */
installNativeStubs();
const h = React.createElement;
const c = new Proxy({}, { get: () => "#000" }) as never;
const textOf = (node: HostNode | string): string =>
  typeof node === "string"
    ? node
    : node.children.map(textOf).join(" ").replaceAll(/\s+/g, " ").trim();

async function mountBoard(
  compact: boolean,
  setup?: (fixture: Awaited<ReturnType<typeof planningFixture>>) => void,
  colors: BoardTheme["colors"] = c,
  /** The Rust task list read: served rows, a read that never settles, or a failed read. */
  taskRead: "rows" | "pending" | "error" = "rows",
) {
  const fixture = planningFixture();
  setup?.(fixture);
  const { MainSurface } = await import("../client/queue");
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const rows: unknown = rustOrderRows();
  const base = required(
    (
      await createRustBoardTransport(async () => Response.json(rows)).list(
        new AbortController().signal,
      )
    )[0],
    "the first fixture task row",
  );
  const boardTransport = createRustBoardTransport(async () => {
    if (taskRead === "pending") return new Promise<Response>(() => {});
    if (taskRead === "error")
      return Response.json({ error: { message: "Task engine unavailable" } }, { status: 503 });
    return Response.json(
      fixture.tasks
        .map((task) => ({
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
          stateLabel:
            task.phase === "reviewing"
              ? "In review"
              : task.phase.charAt(0).toUpperCase() + task.phase.slice(1),
        }))
        .concat(
          fixture.outcomes.map((outcome, index) => ({
            ...base,
            identity: {
              ...base.identity,
              id: outcome.taskId,
              reference: `roadmap#${100 + index}`,
              repository: "fixture/roadmap",
            },
            title: outcome.title,
            number: 100 + index,
            reference: `roadmap#${100 + index}`,
            lanes: outcome.lanes,
            phase: outcome.outcome,
            attention: "finished",
            stateLabel: outcome.outcome,
            pullRequest:
              outcome.prNumber === null
                ? null
                : {
                    url: `https://github.com/fixture/roadmap/pull/${outcome.prNumber}`,
                    head: "a".repeat(40),
                  },
            lifecycle: { ...base.lifecycle, finishedAtMs: Date.parse(outcome.finishedAt) },
          })),
        ),
    );
  });
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: fixture.invoke,
        children: h(MainSurface, {
          theme: { colors },
          layout: { compact },
          ...rustSurfaceProps(client, boardTransport),
        }),
      }),
    }),
  );
  const waitFor = (label: string | RegExp) => waitForLabel(ui, label);
  return {
    ui,
    waitFor,
    fixture,
    close() {
      ui.update(h("View"));
      client.clear();
    },
  };
}

void test("1531 wide: the list groups projects with a status line in words, and the first project shows its roadmap", async () => {
  const board = await mountBoard(false);
  const { ui, waitFor } = board;
  try {
    await waitFor(planningEntry);
    ui.press(planningEntry);
    await waitFor(
      "Status for roadmap: 1 need you · 2 active lanes · 2 queued lanes · 4 tasks live",
    );
    // The probe task sits in two lanes; summing the lanes' counts would say 5 (Spec 019: count it once).
    assert.match(textOf(ui.get("Active projects")), /roadmap/);
    assert.match(textOf(ui.get("Dormant projects")), /dormant[\s\S]*No recent activity/);
    assert.equal(
      ui.query(/^Plan for /)?.props.accessibilityLabel,
      "Plan for roadmap",
      "the first active project opens with no accordion in the list",
    );

    const plan = textOf(ui.get("Plan for roadmap"));
    assert.match(plan, /Plan updated just now by the roadmap planner/);
    assert.doesNotMatch(
      plan,
      /Version \d|version \d|step \d+ of/,
      "no version number or step counter in the read view",
    );
    assert.match(
      textOf(ui.get("Focus")),
      /Queue stops stalling or misreporting work silently/,
      "the focus is the first Now lane's aim",
    );
    const now = textOf(ui.get("Now column")),
      next = textOf(ui.get("Next column")),
      later = textOf(ui.get("Later column"));
    assert.match(now, /Being worked on[\s\S]*Queue reliability[\s\S]*BB as a host/);
    assert.match(
      now,
      /Done when[\s\S]*Milestone QA passes and one observed week needs no manual unsticking\./,
    );
    assert.match(next, /Starts when a Now lane finishes[\s\S]*Activity types/);
    assert.match(later, /Planned, not scheduled[\s\S]*Native containers/);
    assert.doesNotMatch(later, /Board UI/, "a finished lane leaves the columns");
    assert.ok(ui.get("1 need you in Queue reliability"), "the card carries the attention pill");
    assert.equal(ui.query("1 need you in BB as a host"), undefined);
    assert.ok(
      ui.get(
        "Progress for Queue reliability: 1 need you, 1 working, 1 in review, 1 queued, 2 finished",
      ),
    );
    ui.press("Finished lanes, 2");
    assert.ok(ui.get("Open lane Board UI, finished"));
    assert.ok(ui.get("Open lane Containers spike, finished"));
    assert.doesNotMatch(
      textOf(ui.get("Later column")),
      /Containers spike/,
      "the live plan has dropped the closed spike",
    );
    ui.press("Show roadmap plan history");
    await waitFor("Now in version 2");
    assert.match(
      textOf(ui.get("Plan history for roadmap")),
      /Version 2 · saved .* by the roadmap planner · the latest/,
      "History holds the version",
    );
    // The latest save as stored, not the live projection: the spike closed after it was saved.
    assert.match(
      textOf(ui.get("Later in version 2")),
      /Containers spike · Done when The spike says go or no-go\. · Two days, then decide\./,
      "each saved entry shows its finish line and note",
    );
    assert.match(
      textOf(ui.get("Now in version 2")),
      /BB as a host · Done when .* · The pilot finished\. Waiting for the next real opt-in task\./,
    );
    ui.press("Show the earlier version of the roadmap plan");
    await waitFor("Now in version 1");
    assert.match(
      textOf(ui.get("Plan history for roadmap")),
      /Version 1 · saved .* · not the latest/,
      "History pages back through plan.get",
    );
    assert.match(textOf(ui.get("Later in version 1")), /Native containers/);
    assert.match(
      textOf(ui.get("Now in version 1")),
      /BB as a host · Done when .* · Waiting for the next real opt-in task\./,
      "version 1 keeps the note it was saved with",
    );
    assert.equal(
      ui.get("Show the earlier version of the roadmap plan").props.disabled,
      true,
      "version 1 is the first save",
    );
    ui.press("Show the later version of the roadmap plan");
    await waitFor("Now in version 2");
    assert.match(textOf(ui.get("Plan history for roadmap")), /Version 2 · .* · the latest/);
    ui.press("Edit roadmap plan");
    assert.ok(ui.get("Draft plan for roadmap"), "Edit plan opens today's editor");
  } finally {
    board.close();
  }
});

void test("1531 wide: the columns sit side by side, and See all pages through the lane's whole finished history", async () => {
  const board = await mountBoard(false);
  const { ui, waitFor } = board;
  try {
    await waitFor(planningEntry);
    ui.press(planningEntry);
    await waitFor("Open lane BB as a host");
    assert.equal(ui.get("Roadmap").props.style.flexDirection, "row");
    ui.press("Open lane BB as a host");
    await waitFor("See all finished work in BB as a host");
    const before = textOf(ui.get("Recently finished"));
    assert.match(before, /13 in total/);
    assert.doesNotMatch(before, /Host follow-up 1 /, "only the newest show before See all");
    ui.press("See all finished work in BB as a host");
    for (
      let i = 0;
      i < 400 && !/Sibling and callback parity/.test(textOf(ui.get("Recently finished")));
      i++
    )
      await new Promise((resolve) => setTimeout(resolve, 5));
    const all = textOf(ui.get("Recently finished"));
    assert.equal(
      (all.match(/✓/g) ?? []).length,
      12,
      "every finished task, past the lane view's ten",
    );
    assert.match(all, /Sibling and callback parity for BB/);
    assert.match(
      all,
      /✕ Abandoned host probe Cancelled ·/,
      "cancelled work counts in the total, so See all lists it too",
    );
    assert.equal(
      ui.query("Show more finished work in BB as a host"),
      undefined,
      "the search said there is no more",
    );
  } finally {
    board.close();
  }
});

void test("1616 mounted: board pane dividers appear at wide widths and disappear when narrow", async () => {
  const board = await mountBoard(false);
  const { ui, waitFor } = board;
  try {
    await waitFor("Nucleus navigation");
    ui.press(/^Needs you/);
    const panel = ui
      .ofType("View")
      .find(
        (node) =>
          typeof node.props.onLayout === "function" &&
          node.props.style?.flex === 1 &&
          node.props.style?.backgroundColor === "#000",
      );
    assert.ok(panel, "the board panel reports its measured width");
    panel.props.onLayout({ nativeEvent: { layout: { width: 1280, height: 900 } } });
    assert.equal(
      ui.ofType("View").filter((node) => node.props.style?.borderRightWidth === 1).length,
      2,
      "wide menu/list/detail panes have both dividers",
    );

    panel.props.onLayout({ nativeEvent: { layout: { width: 600, height: 900 } } });
    assert.equal(
      ui.ofType("View").some((node) => node.props.style?.borderRightWidth === 1),
      false,
      "narrow stacked navigation and list have no vertical dividers",
    );
  } finally {
    board.close();
  }
});

void test("1531 wide: a project whose only record is a new lane shows that lane's time as its last activity", async () => {
  // The no-work project gains a lane and nothing else (review 6010408992).
  const board = await mountBoard(false, (fixture) =>
    fixture.addLane({
      key: "dormant-lane",
      title: "Dormant lane",
      aim: "A lane for the project with no work.",
      repositories: [{ origin: "fixture/dormant", path: "/fixture/dormant" }],
    }),
  );
  const { ui, waitFor } = board;
  try {
    await waitFor(planningEntry);
    ui.press(planningEntry);
    await waitFor("Project row dormant");
    assert.match(
      textOf(ui.get("Project row dormant")),
      /^dormant (just now|\d+m) /,
      "the lane record gives the row an age",
    );
  } finally {
    board.close();
  }
});

void test("1531 wide: projects without activity show the dormant state", async () => {
  const board = await mountBoard(false);
  try {
    await board.waitFor(planningEntry);
    board.ui.press(planningEntry);
    await board.waitFor("Project row idle");
    board.ui.press("Project row idle");
    assert.match(textOf(board.ui.get("Dormant")), /No recent activity/);
    assert.equal(board.ui.query("Focus"), undefined);
    board.ui.press("Project row dormant");
    assert.match(textOf(board.ui.get("Dormant")), /No recent activity/);
    assert.equal(board.ui.query("Roadmap"), undefined);
  } finally {
    board.close();
  }
});

void test("1531 wide: a lane page shows its finish line, why it is open, status, work, leads and finished work, with a breadcrumb back", async () => {
  const board = await mountBoard(false);
  const { ui, waitFor } = board;
  try {
    await waitFor(planningEntry);
    ui.press(planningEntry);
    await waitFor("Open lane Queue reliability");
    ui.press("Open lane Queue reliability");
    await waitFor("#1, Spec 067 batch 2: run.start and phase.set");
    await waitFor("Open lead Show the stuck cause on every card");
    const page = textOf(ui.get("Lane Queue reliability"));
    assert.match(textOf(ui.get("Breadcrumb")), /Planning › roadmap › Queue reliability/);
    assert.match(page, /Now[\s\S]*Open/);
    assert.match(textOf(ui.get("Aim")), /every stuck state has a visible cause and an exit/);
    const finish = textOf(ui.get("Finish line"));
    assert.match(finish, /Milestone QA passes and one observed week needs no manual unsticking\./);
    assert.match(
      textOf(ui.get("Latest status")),
      /Spec 067 is landing in six batches[\s\S]*the roadmap planner · just now/,
    );
    const flight = textOf(ui.get("In flight"));
    assert.match(flight, /4 tasks/);
    assert.match(flight, /#1[\s\S]*Spec 067 batch 2[\s\S]*In review/);
    assert.match(flight, /Blocked/);
    assert.match(textOf(ui.get("Waiting to start")), /Show the stuck cause on every card/);
    const finished = textOf(ui.get("Recently finished"));
    assert.match(finished, /2 in total/);
    assert.match(finished, /Spec 067 batch 1: typed decision fields/);
    assert.ok(ui.get("Live tasks: 4"));
    assert.ok(ui.get("Need you: 1"));
    assert.ok(ui.get("Leads waiting: 1"));
    assert.ok(ui.get("roadmap: Now"), "the plans it is in, with their horizons");
    assert.doesNotMatch(
      page,
      /step \d+ of|Shared by|plan orders this lane separately/,
      "no step counter or shared-lane caveat",
    );
    ui.press("Show details for Queue reliability");
    assert.ok(ui.get("Lane repositories"), "the key and repositories stay under Details");
    ui.press("Back to roadmap");
    assert.ok(ui.get("Plan for roadmap"));
    assert.equal(ui.query("Lane Queue reliability"), undefined);
  } finally {
    board.close();
  }
});

void test("1531 medium: the roadmap opens in place of the list, and the lane page opens in the modal with the same breadcrumb", async () => {
  const colors = {
    surface0: "#fcfcfc",
    surface1: "#fcfcfc",
    surface2: "#ffffff",
    surfaceNavigation: "#fafafa",
    foreground: "#27272a",
    foregroundMuted: "#71717b",
    accent: "#1b4ed8",
    accentForeground: "#ffffff",
    border: "#e4e4e7",
    statusSuccess: "#2aa56d",
    statusWarning: "#fe9a00",
    statusDanger: "#fb2c36",
  };
  const board = await mountBoard(true, undefined, colors);
  const { ui, waitFor } = board;
  try {
    await waitFor(planningEntry);
    ui.press(planningEntry);
    await waitFor("Project row roadmap");
    assert.equal(ui.query(/^Plan for /), undefined, "the list shows first without a detail pane");
    ui.press("Project row roadmap");
    assert.ok(ui.get("Plan for roadmap"));
    assert.equal(ui.query("Project row idle"), undefined, "the roadmap takes the list pane");
    assert.equal(
      ui.get("Roadmap").props.style.flexDirection,
      "column",
      "without a detail pane the columns stack",
    );
    ui.press("Open lane Queue reliability");
    const dialog = await waitFor("Lane detail");
    assert.match(textOf(dialog), /Planning › roadmap › Queue reliability/);
    assert.match(textOf(dialog), /Finish line/);
    ui.press("Back to roadmap");
    assert.equal(ui.query("Lane detail"), undefined);
    assert.ok(ui.get("Plan for roadmap"));
    ui.press("Back to Planning");
    assert.ok(ui.get("Project row idle"), "Planning returns to the project list");
    const panel = ui
      .ofType("View")
      .find(
        (node) =>
          typeof node.props.onLayout === "function" &&
          node.props.style?.backgroundColor === colors.surface0,
      );
    assert.ok(panel, "the board measures its panel");
    panel.props.onLayout({ nativeEvent: { layout: { width: 400, height: 800 } } });
    ui.press("Project row roadmap");
    assert.equal(
      ui.get("Open lane Queue reliability").props.style.backgroundColor,
      colors.surface2,
      "the narrow light board keeps the raised lane card when the former list fill equaled the section shade",
    );
  } finally {
    board.close();
  }
});

type Invoke = Parameters<typeof PluginRpcProvider>[0]["invoke"];

/** A lane card's progress label, which carries its counts or why they are missing. */
const progressLabel = (ui: { query: (label: RegExp) => HostNode | undefined }, title: string) => {
  const label: unknown = ui.query(new RegExp(`^Progress for ${title}: `))?.props.accessibilityLabel;
  return typeof label === "string" ? label : undefined;
};

/** The Rust adapter's lane views carry no counts (`boardLane`): the board joins them from the task list. */
function withWireLaneCounts(fixture: Awaited<ReturnType<typeof planningFixture>>) {
  const invoke = fixture.invoke;
  const wireCounts: Invoke = async (method: string, input: unknown) => {
    const reply = await invoke(method, input);
    if (method !== "queue.plans") return reply;
    return plans.output.parse(reply).map((plan) => ({
      ...plan,
      laneViews: plan.laneViews?.map((lane) => ({
        ...lane,
        liveByPhase: {},
        terminalCount: 0,
        recentOutcomes: [],
      })),
    }));
  };
  Object.assign(fixture, { invoke: wireCounts });
}

void test("2105 wide: an unread or failed task list shows lane counts as unavailable, and a read list shows real zeros", async () => {
  for (const [taskRead, word] of [
    ["pending", "loading task counts"],
    ["error", "task counts unavailable"],
  ] as const) {
    const board = await mountBoard(false, withWireLaneCounts, c, taskRead);
    const { ui, waitFor } = board;
    try {
      await waitFor(planningEntry);
      ui.press(planningEntry);
      // Without the task list no project has activity, so the roadmap is picked by hand.
      await waitFor("Project row roadmap");
      ui.press("Project row roadmap");
      await waitFor(`Progress for Queue reliability: ${word}`);
      assert.equal(progressLabel(ui, "Activity types"), `Progress for Activity types: ${word}`);
      assert.doesNotMatch(
        textOf(ui.get("Roadmap")),
        /\d+ finished/,
        `${taskRead}: an unread task list never prints a count`,
      );
    } finally {
      board.close();
    }
  }
  const board = await mountBoard(false, withWireLaneCounts);
  const { ui, waitFor } = board;
  try {
    await waitFor(planningEntry);
    ui.press(planningEntry);
    await waitFor(/^Progress for Queue reliability: .*2 finished$/);
    assert.equal(
      progressLabel(ui, "Activity types"),
      "Progress for Activity types: 0 finished",
      "a lane with no tasks in a read list is a real zero",
    );
    assert.doesNotMatch(textOf(ui.get("Roadmap")), /task counts/i);
  } finally {
    board.close();
  }
});

void test("2105 wide: a lead opened from Planning shows the project's assigned badge", async () => {
  const badge: ProjectBadge = { monogram: "ZQ", color: "blue" };
  const lead = itemGet.output.parse({
    id: "lead-reliability",
    kind: "lead",
    projectKey: "roadmap",
    projectName: "roadmap",
    title: "Show the stuck cause on every card",
    body: "Every stuck card should say why.",
    lanes: ["reliability"],
    repositories: [{ origin: "fixture/roadmap", bound: true }],
    author: "planner",
    state: "open",
    reason: null,
    disposition: null,
    briefComplexity: null,
    revisitAt: null,
    taskId: null,
    version: 1,
    createdAtMs: null,
    updatedAtMs: null,
    history: [],
  });
  const board = await mountBoard(false, (fixture) => {
    const invoke = fixture.invoke;
    const withBadges: Invoke = async (method: string, input: unknown) => {
      if (method === "item.get") return lead;
      const reply = await invoke(method, input);
      // Planning reads its projects and badges apart from the board state, which has none.
      return method === "rust.planning-projects"
        ? {
            ...rustPlanningProjects.output.parse(reply),
            repositoryBadges: { "/fixture/roadmap": badge },
          }
        : reply;
    };
    Object.assign(fixture, { invoke: withBadges });
  });
  const { ui, waitFor } = board;
  const marks = (monogram: string) =>
    ui
      .ofType("Text")
      .filter((node) => node.props.accessibilityElementsHidden && textOf(node) === monogram);
  try {
    await waitFor(planningEntry);
    ui.press(planningEntry);
    await waitFor("Open lane Queue reliability");
    ui.press("Open lane Queue reliability");
    await waitFor("Open lead Show the stuck cause on every card");
    ui.press("Open lead Show the stuck cause on every card");
    await waitFor(/^State: /);
    assert.ok(marks("ZQ").length > 0, "the assigned badge is drawn");
    assert.equal(marks("RP").length, 0, "the lead never falls back to the generated badge");
  } finally {
    board.close();
  }
});

void test("2136 wide: an unread task list leaves the plan editor, lane page and mark-done saying the counts are missing", async () => {
  for (const [taskRead, word] of [
    ["pending", "Loading task counts"],
    ["error", "Task counts unavailable"],
  ] as const) {
    const board = await mountBoard(false, withWireLaneCounts, c, taskRead);
    const { ui, waitFor } = board;
    try {
      await waitFor(planningEntry);
      ui.press(planningEntry);
      await waitFor("Project row roadmap");
      ui.press("Project row roadmap");
      await waitFor("Plan for roadmap");
      // A step names why its counts are missing instead of printing "0 done · 0 live".
      ui.press("Edit roadmap plan");
      await waitFor("Draft plan for roadmap");
      const now = textOf(ui.get("Now band"));
      assert.match(now, new RegExp(`${word} · \\d+ open leads`));
      assert.doesNotMatch(now, /\d+ done · \d+ live/);
    } finally {
      board.close();
    }
  }

  const board = await mountBoard(false, withWireLaneCounts, c, "error");
  const { ui, waitFor } = board;
  try {
    await waitFor(planningEntry);
    ui.press(planningEntry);
    await waitFor("Project row roadmap");
    ui.press("Project row roadmap");
    await waitFor("Open lane Queue reliability");
    ui.press("Open lane Queue reliability");
    await waitFor("Lane Queue reliability");
    const page = textOf(ui.get("Lane Queue reliability"));
    assert.match(textOf(ui.get("At a glance")), /Task counts unavailable/);
    assert.match(textOf(ui.get("In flight")), /Task counts unavailable/);
    assert.match(textOf(ui.get("Recently finished")), /Task counts unavailable/);
    assert.doesNotMatch(page, /Live tasks: 0|Finished: 0|0 in total|Nothing finished yet\./);
    ui.press("Mark done Queue reliability");
    const confirm = ui
      .all(/^Mark Queue reliability done confirmation$/)
      .map(textOf)
      .join(" ");
    assert.match(confirm, /Task counts unavailable/);
    assert.doesNotMatch(confirm, /live task/);
  } finally {
    board.close();
  }
});
