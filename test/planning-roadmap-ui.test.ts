import type { LaneView } from "../shared/schema/lanes";
import type { LeadListFacts } from "../shared/schema/leads";
import type { Project } from "../shared/schema/projects";
import type { ProjectPlan } from "../shared/schema/plans";
import type { PlanningActivityTask, PlanningStatusTask } from "../shared/planning-read";
import { test } from "node:test";
import assert from "node:assert/strict";
import React, { useState } from "react";
import { mount, useNativeStubs, type HostNode } from "./support/render";
import { recentProjectActivity } from "./support/project-activity";

import type { ProjectActivity } from "../shared/project-activity";
import type { PlanEdit, PlanSection } from "../client/planning-panel";

useNativeStubs();
const h = React.createElement;
const c = new Proxy({}, { get: () => "#000" }) as never;
const repo = (name: string) => ({ origin: `owner/${name}`, path: `/${name}` });
const project = (key: string): Project =>
  ({
    key,
    name: key,
    repositories: [repo(key)],
    primary: repo(key),
    owner: {
      agentId: "thread",
      assignedBy: "operator",
      assignedAt: "2026-10-03T00:00:00.000Z",
      note: "",
    },
  }) as Project;
const projects: [Project, Project, Project] = [project("alpha"), project("beta"), project("gamma")];
const entry = (lane: string, horizon: "now" | "next" | "later", doneWhen?: string) => ({
  lane,
  note: "",
  horizon,
  ...(doneWhen ? { doneWhen } : {}),
});
const lane = (key: string) =>
  ({
    key,
    title: `Title ${key}`,
    aim: `Aim ${key}`,
    status: "active",
    repositories: [repo("alpha")],
    liveByPhase: { working: 1 },
    terminalCount: 3,
    lastActivityAt: "2026-10-02T10:00:00Z",
  }) as unknown as LaneView;
const latest: ProjectPlan = {
  project: "alpha",
  version: 4,
  author: null,
  createdAt: null,
  entries: [
    entry("n1", "now", "Ship it"),
    entry("n2", "now"),
    entry("x1", "next", "Then this"),
    entry("l1", "later"),
    entry("joined", "now"),
  ],
  done: [
    {
      ...entry("d-old", "now"),
      status: "done",
      closedAt: "2026-09-01T00:00:00Z",
    },
    {
      ...entry("d-new", "later"),
      status: "abandoned",
      closedAt: "2026-10-01T00:00:00Z",
    },
  ],
};
const saved: ProjectPlan = { ...latest, entries: latest.entries.slice(0, 4) };
const lanes = ["n1", "n2", "x1", "l1", "joined", "unplanned", "d-old", "d-new"].map(lane);

const liveTask = (id: string, phase: string, laneKeys: string[]) =>
  ({
    id,
    phase,
    lanes: laneKeys,
    repoPath: "/alpha",
    repository: "owner/alpha",
  }) as unknown as PlanningStatusTask & PlanningActivityTask;

type MountOver = {
  sections?: PlanSection[];
  compact?: boolean;
  saveErrors?: Record<string, string>;
  onRetryPlans?: () => void;
  plansError?: string;
  lanesLoading?: boolean;
  lanesError?: string;
  lanes?: LaneView[];
  leads?: LeadListFacts[];
  projectActivity?: ProjectActivity[];
  tasks?: readonly (PlanningStatusTask & PlanningActivityTask)[];
  readPlanVersion?: (project: string, version: number) => Promise<ProjectPlan>;
};

async function mountTab(over: MountOver = {}) {
  const { PlanningTab } = await import("../client/planning-panel");
  const log = {
    saves: [] as Array<[string, PlanEdit]>,
    closed: [] as string[],
    reopened: [] as string[],
  };
  function Harness() {
    const [edits, setEdits] = useState<Record<string, PlanEdit>>({});
    return h(PlanningTab, {
      sections: over.sections ?? [{ project: projects[0], latest, saved }],
      lanes,
      leads: over.leads ?? [],
      edits,
      selectedLane: "",
      step: "plan",
      compact: false,
      busy: false,
      lanePanel: null,
      onStep: () => {},
      onOpenLane: () => {},
      onEdit: (p: string, edit: PlanEdit) => setEdits((prev) => ({ ...prev, [p]: edit })),
      onSave: (p: string, edit: PlanEdit) => log.saves.push([p, edit]),
      onCancel: () => setEdits({}),
      onCloseLane: (lane: string, project: string, note: string) =>
        log.closed.push(`${project}/${lane}: ${note}`),
      onReopenLane: (l: string) => log.reopened.push(l),
      c,
      projectActivity: recentProjectActivity(projects),
      ...over,
    });
  }
  return { ui: mount(h(Harness)), log };
}

test("041-1 / 1531 rendered: one project shows its roadmap; several list as rows with the first open and one roadmap at a time; no selector", async () => {
  const one = (await mountTab()).ui;
  assert.ok(one.get("Plan for alpha"));
  assert.doesNotMatch(
    one.text(),
    /project planner missing/,
    "the planner gap is the Projects problem icon now",
  );
  assert.equal(one.query(/^Plan project /), undefined);
  const many = (
    await mountTab({
      lanes: lanes.map((item) =>
        item.key === "n1" ? { ...item, liveByPhase: { blocked: 2 } } : item,
      ),
      // Two blocked tasks and one working task that sits in two lanes: each counts once.
      tasks: [
        liveTask("t1", "blocked", ["n1"]),
        liveTask("t2", "blocked", ["n1"]),
        liveTask("t3", "working", ["n2", "x1"]),
      ],
      sections: [
        { project: projects[0], latest, saved },
        { project: projects[1] },
        { project: projects[2] },
      ],
    })
  ).ui;
  assert.equal(many.all(/^Project row /).length, 3);
  assert.deepEqual(
    many.all(/^Plan for /).map((node) => node.props.accessibilityLabel),
    ["Plan for alpha"],
    "the first project opens beside the list",
  );
  assert.ok(
    many.get("Status for alpha: 2 need you · 3 active lanes · 2 queued lanes · 3 tasks live"),
    "the row says where the project stands in words",
  );
  assert.doesNotMatch(
    many.text(),
    /\d+ now · \d+ next · \d+ later · \d+ live/,
    "the row does not lead with repeated counts",
  );
  assert.equal(many.query(/^Plan project /), undefined, "no selector in the tab");
  many.press("Project row beta");
  assert.deepEqual(
    many.all(/^Plan for /).map((node) => node.props.accessibilityLabel),
    ["Plan for beta"],
  );
  assert.equal(many.get("Project row beta").props.accessibilityState.selected, true);
});

test("stalled runways keep a quiet project active and add to its attention count", async () => {
  const { ui } = await mountTab({
    projectActivity: [],
    sections: [
      {
        project: projects[0],
        latest: { ...latest, stalledRunways: 2 },
        saved,
      },
      { project: projects[1] },
    ],
    tasks: [liveTask("blocked", "blocked", ["n1"])],
  });
  assert.ok(ui.get("Active projects"));
  assert.ok(ui.get("Dormant projects"));
  assert.ok(ui.get("Status for alpha: 3 need you · 3 active lanes · 2 queued lanes · 1 task live"));
  assert.ok(ui.get("Plan for alpha"));
});

test("all-projects rows render each project plan and counts, and Views contain no raw text children", async () => {
  const betaLatest: ProjectPlan = {
    ...latest,
    project: "beta",
    version: 7,
    entries: [entry("b1", "now"), entry("b2", "next"), entry("b3", "later")],
  };
  const betaLanes = ["b1", "b2", "b3"].map(lane);
  const longName = "Beta project with a deliberately long accessible name";
  const longTitle = "Lane title that remains readable in a narrow project row";
  const leads: LeadListFacts[] = [
    {
      id: "alpha-lead",
      title: "Alpha lead",
      state: "open",
      lanes: ["n1"],
      repositories: [repo("alpha")],
    },
    {
      id: "beta-lead",
      title: "Beta lead",
      state: "open",
      lanes: ["b2"],
      repositories: [repo("beta")],
    },
  ];
  const [firstBetaLane] = betaLanes;
  assert.ok(firstBetaLane);
  betaLanes[0] = { ...firstBetaLane, title: longTitle };
  for (const compact of [false, true]) {
    const { ui } = await mountTab({
      compact,
      lanes: [...lanes, ...betaLanes],
      leads,
      sections: [
        { project: projects[0], latest, saved },
        {
          project: { ...projects[1], name: longName },
          latest: betaLatest,
          saved: betaLatest,
        },
      ],
    });
    assert.match(ui.text(), /3 active lanes · 2 queued lanes/);
    assert.doesNotMatch(ui.text(), /\d+ now · \d+ next · \d+ later · \d+ live/);
    assert.equal(ui.get("Project row alpha").props.accessibilityRole, "button");
    assert.ok(ui.get(`Project row ${longName}`));
    for (const view of ui.ofType("View"))
      assert.equal(
        view.children.some((child) => typeof child === "string"),
        false,
        `raw text child under View ${view.props.accessibilityLabel ?? ""}`,
      );
  }
});

test("all-projects rows keep loading and failed reads distinct from an empty plan", async () => {
  const sections: PlanSection[] = [{ project: projects[0] }, { project: projects[1] }];
  const loading = (await mountTab({ sections })).ui;
  assert.equal(loading.all(/^Loading plan for /).length, 2);
  assert.doesNotMatch(loading.text(), /No now step|0 now · 0 next/);
  const betaLatest: ProjectPlan = {
    ...latest,
    project: "beta",
    version: 7,
    entries: [entry("b1", "now")],
  };
  const laneLoading = (
    await mountTab({
      sections: [
        { project: projects[0], latest, saved },
        { project: projects[1], latest: betaLatest, saved: betaLatest },
      ],
      lanesLoading: true,
    })
  ).ui;
  assert.equal(
    laneLoading.all(/^Loading plan for /).length,
    2,
    "known plans still wait for the lane facts used by their counts",
  );
  assert.doesNotMatch(laneLoading.text(), /No now step|0 now · 0 next/);
  let retries = 0;
  const failed = (
    await mountTab({
      sections: sections.map((section) => ({
        ...section,
        error: "plans request failed",
      })),
      onRetryPlans: () => retries++,
    })
  ).ui;
  assert.equal(failed.all(/^Plan unavailable for /).length, 2);
  assert.match(failed.text(), /Couldn’t load the plan: plans request failed/);
  assert.doesNotMatch(failed.text(), /No now step|0 now · 0 next/);
  failed.press("Retry plan and lane reads for alpha");
  assert.equal(retries, 1);
  const laneFailure = (
    await mountTab({
      sections: [
        { project: projects[0], latest, saved },
        { project: projects[1], latest: betaLatest, saved: betaLatest },
      ],
      lanesError: "queue.snapshot failed",
      onRetryPlans: () => retries++,
    })
  ).ui;
  assert.equal(laneFailure.all(/^Plan unavailable for /).length, 2);
  assert.match(laneFailure.text(), /Couldn’t load lanes: queue\.snapshot failed/);
  assert.doesNotMatch(laneFailure.text(), /No now step|0 now · 0 next/);
});

test("041-2 / 1531 rendered: Now, Next and Later columns, finished lanes collapsed, unplanned lanes under History", async () => {
  const { ui } = await mountTab();
  const text = (label: string) => JSON.stringify(ui.get(label));
  assert.match(text("Now column"), /Title n1[\s\S]*Title n2[\s\S]*Title joined/);
  assert.match(text("Next column"), /Title x1/);
  assert.match(text("Later column"), /Title l1/);
  assert.match(ui.text(), /Aim n1/);
  assert.match(ui.text(), /Ship it/);
  assert.ok(ui.get("Progress for Title n1: 1 working, 3 finished"));
  assert.equal(
    ui.query("Open lane Title d-old, finished"),
    undefined,
    "finished lanes start collapsed",
  );
  ui.press("Finished lanes, 2");
  assert.deepEqual(
    ui.all(/, (finished|abandoned)$/).map((node) => node.props.accessibilityLabel),
    ["Open lane Title d-new, abandoned", "Open lane Title d-old, finished"],
  );
  ui.press("Finished lanes, 2");
  assert.equal(ui.query("Open lane Title d-new, abandoned"), undefined);
  assert.ok(
    ui.get("Open lane Title joined"),
    "current plan membership ignores the lagging saved read",
  );
  assert.equal(
    ui.query("Open lane Title unplanned"),
    undefined,
    "unplanned lanes stay out of the columns",
  );
  ui.press("Show alpha plan history");
  assert.match(JSON.stringify(ui.get("Plan history for alpha")), /Version 4/);
  // "joined" sits in the live projection but not in version 4 as saved, so it is not planned yet.
  assert.match(
    JSON.stringify(ui.get("Plan history for alpha")),
    /2 lanes are not in the plan yet: Title joined, Title unplanned/,
  );
  assert.doesNotMatch(
    JSON.stringify(ui.get("Now in version 4")),
    /Title joined/,
    "the saved membership never lists a lane that joined after it",
  );
});

test("1599 rendered: side by side, each column scrolls its own lanes under its heading, with the header and Focus outside; a narrow pane keeps one scrolling pane", async () => {
  const { ui } = await mountTab();
  const within = (root: HostNode, target: HostNode): boolean =>
    root.children.some(
      (child) => typeof child !== "string" && (child === target || within(child, target)),
    );
  const descendants = (root: HostNode): HostNode[] =>
    root.children.flatMap((child) =>
      typeof child === "string" ? [] : [child, ...descendants(child)],
    );
  const textOf = (node: HostNode | string): string =>
    typeof node === "string" ? node : node.children.map((child) => textOf(child)).join("");
  const resize = (width: number) =>
    ui.get("Planning project").props.onLayout({
      nativeEvent: { layout: { width } },
    });

  resize(1200);
  assert.equal(
    ui.get("Planning project").type,
    "View",
    "side by side, the detail pane does not scroll as a whole",
  );
  const focus = ui.get("Focus");
  const history = ui.get("Show alpha plan history");
  for (const horizon of ["Now", "Next", "Later"]) {
    const scroll = ui.get(`${horizon} lanes`);
    const columnNode = ui.get(`${horizon} column`);
    assert.equal(scroll.type, "ScrollView", `${horizon} lanes scroll on their own`);
    assert.ok(within(columnNode, scroll), `${horizon} scroll sits in its column`);
    const heading = descendants(columnNode).find(
      (node) => node.type === "Text" && textOf(node) === horizon,
    );
    assert.ok(heading, `${horizon} heading sits in its column`);
    assert.ok(!within(scroll, heading), `${horizon} heading stays above its scroll`);
  }
  assert.equal(ui.get("Now column").props.style.borderLeftWidth, undefined);
  for (const horizon of ["Next", "Later"]) {
    const style = ui.get(`${horizon} column`).props.style;
    assert.equal(style.borderLeftWidth, 1, `${horizon} has a wide-layout divider`);
    assert.equal(typeof style.borderColor, "string");
  }
  assert.match(textOf(ui.get("Now lanes")), /Title n1/);
  assert.match(textOf(ui.get("Next lanes")), /Title x1/);
  for (const scroll of ui.ofType("ScrollView")) {
    assert.ok(!within(scroll, focus), "the Focus block is outside every scroll");
    assert.ok(!within(scroll, history), "the plan header is outside every scroll");
  }
  ui.press("Finished lanes, 2");
  assert.ok(
    ui.get("Open lane Title d-old, finished"),
    "finished lanes stay reachable side by side",
  );

  resize(600);
  for (const horizon of ["Now", "Next", "Later"])
    assert.equal(
      ui.get(`${horizon} column`).props.style.borderLeftWidth,
      undefined,
      `${horizon} has no divider when stacked`,
    );
  assert.equal(
    ui.get("Planning project").type,
    "ScrollView",
    "a narrow pane keeps one scrolling pane",
  );
  assert.equal(ui.query("Now lanes"), undefined, "stacked columns have no scroll of their own");
  assert.ok(
    within(ui.get("Planning project"), ui.get("Focus")),
    "stacked, the Focus scrolls with the pane",
  );
});

test("1531 History reads the selected project's own versions, and switching projects starts over at its latest", async () => {
  const betaPlan: ProjectPlan = {
    ...latest,
    project: "beta",
    version: 1,
    entries: [entry("b1", "now")],
  };
  const reads: Array<[string, number]> = [];
  const readPlanVersion = async (project: string, version: number) => {
    reads.push([project, version]);
    return project === "beta" ? betaPlan : { ...saved, version };
  };
  const { ui } = await mountTab({
    lanes: [...lanes, lane("b1")],
    sections: [
      { project: projects[0], latest, saved },
      { project: projects[1], latest: betaPlan, saved: betaPlan },
    ],
    readPlanVersion,
  });
  ui.press("Show alpha plan history");
  ui.press("Show the earlier version of the alpha plan");
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(reads, [
    ["alpha", 4],
    ["alpha", 3],
  ]);
  ui.press("Project row beta");
  ui.press("Show beta plan history");
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(
    reads.at(-1),
    ["beta", 1],
    "beta opens on its own latest save, not alpha's version 3",
  );
  assert.equal(
    reads.some(([project, version]) => project === "beta" && version !== 1),
    false,
  );
  assert.match(
    JSON.stringify(ui.get("Plan history for beta")),
    /Version 1 · saved .* · the latest/,
  );
});

test("041-3 rendered: Next to Now writes a new plan version through Save; unplanned lanes add or close", async () => {
  const { ui, log } = await mountTab();
  assert.equal(ui.query("Move x1 to Now in alpha"), undefined, "reading shows no move controls");
  ui.press("Edit alpha plan");
  ui.press("Move Title x1 in alpha");
  ui.press("Move Title x1 to Now in alpha");
  assert.match(ui.text(), /Unsaved changes/);
  assert.ok(ui.get("Now step x1"));
  assert.equal(ui.query("Next step x1"), undefined);
  ui.press("Save alpha plan");
  const save = log.saves[0];
  assert.ok(save);
  const [name, edit] = save;
  assert.equal(name, "alpha");
  assert.equal(
    edit.version,
    4,
    "saved against the version it was read at, so a stale save is refused by plan.set",
  );
  assert.equal(edit.entries.find((item) => item.lane === "x1")?.horizon, "now");
  assert.equal(
    edit.entries.find((item) => item.lane === "x1")?.doneWhen,
    "Then this",
    "doneWhen survives a move",
  );
  ui.press("1 unplanned lanes");
  ui.press("Mark done Title unplanned");
  assert.ok(ui.get("Mark Title unplanned done"), "marking done asks first");
  assert.match(ui.text(), /No plan lists this lane yet/);
  assert.match(ui.text(), /1 live task/);
  assert.deepEqual(log.closed, [], "the confirmation writes nothing until it is confirmed");
  ui.press("Cancel marking Title unplanned done");
  assert.equal(ui.query("Mark Title unplanned done"), undefined);
  assert.deepEqual(log.closed, [], "cancel writes nothing");
  ui.press("Mark done Title unplanned");
  ui.type("Closing note", "Landed.");
  ui.press("Mark Title unplanned done");
  assert.deepEqual(log.closed, ["alpha/unplanned: Landed."]);
  ui.press("Add unplanned to alpha plan");
  assert.equal(ui.query("1 unplanned lanes"), undefined, "added lanes leave the unplanned list");
  assert.ok(ui.get("Later step unplanned"), "and join Later");
});

test("1536 rendered: finished lanes reopen with no confirmation", async () => {
  const { ui, log } = await mountTab();
  assert.ok(ui.get("Finished lanes, 2"), "the collapsed finished row");
  ui.press("Finished lanes, 2");
  assert.ok(ui.get("Open lane Title d-old, finished"));
  ui.press("Reopen lane Title d-old help");
  assert.match(
    ui.text(),
    /Returns the lane to its saved plan position/,
    "the Reopen explanation lives in a help popover, not inline text",
  );
  ui.press("Reopen lane Title d-old");
  assert.deepEqual(log.reopened, ["d-old"], "reopen writes active with no confirmation");
  ui.press("Reopen lane Title d-new");
  assert.deepEqual(log.reopened, ["d-old", "d-new"]);
});

test("041-4 rendered: a now or next step without doneWhen is marked; later is not", async () => {
  const { ui } = await mountTab();
  assert.ok(ui.get("Done-when not set for n2"));
  assert.equal(ui.query("Done-when not set for n1"), undefined);
  assert.equal(ui.query("Done-when not set for x1"), undefined);
  assert.equal(ui.query("Done-when not set for l1"), undefined);
});

test("041 Drained flag stays hidden until part 2 computes it", async () => {
  const { ui } = await mountTab();
  assert.doesNotMatch(ui.text(), /Drained/);
});

test("Planning renders the current plan while saved membership lags, but waits for the plan itself", async () => {
  const waiting = await mountTab({ sections: [{ project: projects[0] }] });
  assert.match(waiting.ui.text(), /Loading plan…/);
  assert.equal(
    waiting.ui.query("Roadmap"),
    undefined,
    "no roadmap is drawn before the current plan arrives",
  );
  // Saved membership can lag: current plan entries still drive every roadmap group.
  const stale = await mountTab({
    sections: [{ project: projects[0], latest, saved: { ...saved, version: 3 } }],
  });
  assert.ok(stale.ui.get("Roadmap"));
  assert.ok(stale.ui.get("Open lane Title joined"));
  assert.equal(
    stale.ui.query("Open lane Title unplanned"),
    undefined,
    "an actual unplanned lane remains tucked away",
  );
  // A matching version has the same current roadmap.
  const ready = await mountTab();
  assert.ok(ready.ui.get("Roadmap"));
  assert.doesNotMatch(ready.ui.text(), /Loading plan…/);
  // A project that never saved a plan has nothing to wait for (version 0).
  const empty = await mountTab({
    sections: [
      {
        project: projects[1],
        latest: {
          ...latest,
          project: "beta",
          version: 0,
          entries: [],
          done: undefined,
        },
      },
    ],
  });
  assert.doesNotMatch(empty.ui.text(), /Loading plan…/);
  assert.match(empty.ui.text(), /No plan saved yet/);
});

/** A draft with its own spies, for states the stateful harness cannot reach (a conflict, a failed save). */
async function mountDraft(
  sections: PlanSection[],
  draft: PlanEdit | undefined,
  over: MountOver = {},
) {
  const { PlanningTab } = await import("../client/planning-panel");
  const calls = {
    edits: [] as Array<[string, PlanEdit]>,
    saves: [] as Array<[string, PlanEdit]>,
    cancels: [] as string[],
  };
  const ui = mount(
    h(PlanningTab, {
      sections,
      lanes,
      edits: draft ? { alpha: draft } : {},
      selectedLane: "",
      step: "plan",
      compact: false,
      busy: false,
      lanePanel: null,
      onStep: () => {},
      onOpenLane: () => {},
      onEdit: (p: string, edit: PlanEdit) => calls.edits.push([p, edit]),
      onSave: (p: string, edit: PlanEdit) => calls.saves.push([p, edit]),
      onCancel: (p: string) => calls.cancels.push(p),
      c,
      projectActivity: recentProjectActivity(projects),
      ...over,
    }),
  );
  return { ui, calls };
}
/** Now n1 and n2, Next x1 and Later l1 at version 4; the draft moves x1 to Now. */
const movedDraft: PlanEdit = {
  entries: [
    entry("n1", "now", "Ship it"),
    entry("x1", "now", "Then this"),
    entry("n2", "now"),
    entry("l1", "later"),
  ],
  version: 4,
};

test("reading shows no move or save controls at either size; Edit plan opens a draft and Cancel drops it", async () => {
  for (const compact of [false, true]) {
    const { ui } = await mountTab({ compact });
    assert.ok(ui.get("Edit alpha plan"), `Edit plan at compact=${compact}`);
    assert.equal(ui.query("Save alpha plan"), undefined);
    assert.equal(ui.query("Move Title n1 in alpha"), undefined);
    ui.press("Edit alpha plan");
    assert.ok(ui.get("Draft plan for alpha"));
    assert.ok(ui.get("Move Title n1 in alpha"));
    assert.ok(ui.get("Save alpha plan"));
    assert.match(ui.text(), /No changes yet/, "an unchanged draft says so and cannot be saved");
    assert.equal(ui.get("Save alpha plan").props.disabled, true);
    assert.equal(
      ui.query("Edit alpha plan"),
      undefined,
      "the draft replaces the Edit plan control",
    );
    ui.press("Cancel alpha plan changes");
    assert.equal(ui.query("Draft plan for alpha"), undefined);
    assert.ok(ui.get("Edit alpha plan"));
  }
});

test("an empty plan says so; unplanned lanes start it in edit mode, and no lanes says so", async () => {
  const empty: ProjectPlan = {
    project: "alpha",
    version: 0,
    entries: [],
    author: null,
    createdAt: null,
  };
  const bare = await mountTab({
    sections: [{ project: projects[0], latest: empty, saved: empty }],
    lanes: [],
  });
  assert.match(bare.ui.text(), /No lanes for this project yet\./);
  assert.ok(bare.ui.get("Edit alpha plan"), "a project with no plan can still start one");
  const withLanes = await mountTab({
    sections: [{ project: projects[0], latest: empty, saved: empty }],
    lanes: [lane("joined")],
  });
  assert.match(withLanes.ui.text(), /No lanes in the plan yet\. Edit plan to start one\./);
  assert.equal(
    withLanes.ui.query("Add joined to alpha plan"),
    undefined,
    "adding waits for edit mode",
  );
  withLanes.ui.press("Edit alpha plan");
  withLanes.ui.press("1 unplanned lanes");
  withLanes.ui.press("Add joined to alpha plan");
  assert.ok(withLanes.ui.get("Later step joined"));
});

test("a plan that could not be read is an error with a retry, never an empty plan; a refresh failure keeps the last version and says so", async () => {
  let retries = 0;
  const onRetryPlans = () => {
    retries += 1;
  };
  const failed = await mountTab({
    sections: [{ project: projects[0], error: "Network down" }],
    onRetryPlans,
  });
  assert.match(failed.ui.text(), /Couldn’t load this plan: Network down/);
  assert.doesNotMatch(failed.ui.text(), /Loading plan…|No plan yet/);
  failed.ui.press("Retry alpha plan");
  assert.equal(retries, 1);

  const savedFailed = await mountTab({
    sections: [{ project: projects[0], error: "Timed out" }],
    onRetryPlans,
  });
  assert.match(
    savedFailed.ui.text(),
    /Couldn’t load this plan: Timed out/,
    "a plan that has not been read is still an error",
  );
  assert.equal(savedFailed.ui.query("Roadmap"), undefined);

  const stale = await mountTab({
    sections: [{ project: projects[0], latest, saved, error: "Timed out" }],
    onRetryPlans,
  });
  assert.match(
    stale.ui.text(),
    /The latest plan could not be refreshed: Timed out\. This may be out of date\./,
  );
  assert.ok(stale.ui.get("Roadmap"), "the last version read still reads");
  stale.ui.press("Retry refreshing alpha plan");
  assert.equal(retries, 2);
});

test("a kept plan whose refresh failed takes no writes: Edit, Reopen and Save are off, the row says so, and a fresh read turns them back on", async () => {
  const onRetryPlans = () => {};
  const kept = await mountTab({
    sections: [
      { project: projects[0], latest, saved, error: "Timed out" },
      { project: projects[1], latest, saved },
    ],
    onRetryPlans,
  });
  assert.equal(kept.ui.get("Edit alpha plan").props.disabled, true);
  assert.ok(
    kept.ui.query(/^Status for alpha: Plan may be out of date/),
    "the row marks the kept plan",
  );
  assert.match(kept.ui.text(), /Edit and Reopen wait until it reads again/);
  kept.ui.press("Finished lanes, 2");
  assert.equal(kept.ui.get("Reopen lane Title d-old").props.disabled, true);
  kept.ui.press("Retry refreshing alpha plan");

  const draft = await mountDraft(
    [{ project: projects[0], latest, saved, error: "Timed out" }],
    movedDraft,
  );
  assert.ok(draft.ui.get("Draft plan for alpha"), "the draft is kept");
  assert.equal(draft.ui.get("Save alpha plan").props.disabled, true);
  assert.match(draft.ui.text(), /The plan could not be refreshed\. Save when it reads again\./);
  assert.equal(draft.calls.saves.length, 0);

  const fresh = await mountTab({ sections: [{ project: projects[0], latest, saved }] });
  assert.notEqual(fresh.ui.get("Edit alpha plan").props.disabled, true);
  assert.equal(fresh.ui.query(/Plan may be out of date/), undefined);
});

test("an open Mark done confirmation closes when the plan goes stale and cannot close the lane", async () => {
  const { PlanningTab } = await import("../client/planning-panel");
  const closed: string[] = [];
  const page = (error?: string) =>
    h(PlanningTab, {
      sections: [{ project: projects[0], latest, saved, ...(error ? { error } : {}) }],
      lanes,
      edits: { alpha: movedDraft },
      selectedLane: "",
      step: "plan",
      compact: false,
      busy: false,
      lanePanel: null,
      onStep: () => {},
      onOpenLane: () => {},
      onEdit: () => {},
      onSave: () => {},
      onCancel: () => {},
      onCloseLane: (lane: string) => closed.push(lane),
      c,
      projectActivity: recentProjectActivity(projects),
    });
  const ui = mount(page());
  ui.press("1 unplanned lanes");
  ui.press("Mark done Title unplanned");
  assert.ok(ui.all("Mark Title unplanned done confirmation").length > 0);
  ui.update(page("Timed out"));
  assert.equal(
    ui.all("Mark Title unplanned done confirmation").length,
    0,
    "the confirmation closes",
  );
  assert.equal(ui.all("Mark Title unplanned done").length, 0, "its confirm button goes with it");
  assert.deepEqual(closed, []);
});

test("a draft based on an older version is kept, cannot be saved, and offers Reapply or Reload", async () => {
  // Someone saved version 5 while the draft sat on version 4: n2 was dropped and joined was added at Later.
  const v5: ProjectPlan = {
    ...latest,
    version: 5,
    entries: [
      entry("n1", "now", "Ship it"),
      entry("x1", "next", "Then this"),
      entry("l1", "later"),
      entry("joined", "later"),
    ],
  };
  const { ui, calls } = await mountDraft(
    [{ project: projects[0], latest: v5, saved: v5 }],
    movedDraft,
  );
  assert.ok(ui.get("Plan changed for alpha"));
  assert.match(ui.text(), /The plan changed while you were editing/);
  assert.match(
    ui.text(),
    /Version 5 is saved now\. Your draft is based on version 4 and is kept\./,
  );
  assert.ok(ui.get("Draft plan for alpha"), "the draft is still on screen");
  assert.equal(
    ui.get("Save alpha plan").props.disabled,
    true,
    "a stale draft is never saved over the newer plan",
  );

  ui.press("Reapply my changes to alpha plan");
  const rebase = calls.edits[0];
  assert.ok(rebase);
  const [, rebased] = rebase;
  assert.equal(rebased.version, 5, "reapply moves the draft onto the saved version");
  assert.deepEqual(
    rebased.entries.map((item) => [item.lane, item.horizon]),
    [
      ["n1", "now"],
      ["x1", "now"],
      ["l1", "later"],
      ["joined", "later"],
    ],
    "the draft keeps its Now choice for x1, drops n2 which the saved plan no longer has, and takes joined from the saved plan",
  );

  ui.press("Reload alpha plan and discard draft");
  assert.deepEqual(calls.cancels, ["alpha"]);
});

test("a failed save shows why, keeps the draft, and stays retryable", async () => {
  const { ui, calls } = await mountDraft([{ project: projects[0], latest, saved }], movedDraft, {
    saveErrors: { alpha: "Lane n1 is not in this repository" },
  });
  assert.match(ui.text(), /Not saved: Lane n1 is not in this repository\. Your draft is kept\./);
  assert.ok(ui.get("Draft plan for alpha"));
  assert.equal(ui.get("Save alpha plan").props.disabled, false);
  ui.press("Save alpha plan");
  const save = calls.saves[0];
  assert.ok(save);
  assert.equal(save[1].version, 4);
});

test("milestones group active members and show barrier and planner waits", async () => {
  const milestone = {
    projectId: "alpha",
    id: "m1",
    revision: 1,
    title: "Release scope",
    scope: "",
    targetKind: "release" as const,
    status: "qa_failed" as const,
    waitingState: "qa_failed" as const,
    members: [
      { laneKey: "n1", state: "active" as const, laneStatus: "open" as const },
      { laneKey: "d-old", state: "active" as const, laneStatus: "done" as const },
      { laneKey: "x1", state: "ended" as const, laneStatus: "open" as const },
    ],
    currentBarrier: {
      attempt: 2,
      state: "closed" as const,
      phase: "qa" as const,
      verdict: "fail" as const,
      pinSha: "0123456789abcdef",
      qaResult: { verdict: "fail" as const, faults: ["Tests failed"] },
    },
  };
  const { ui } = await mountTab({
    sections: [{ project: projects[0], latest: { ...latest, milestones: [milestone] }, saved }],
  });
  const group = JSON.stringify(ui.get("Milestone Release scope"));
  assert.match(group, /Title n1/);
  assert.match(group, /Title d-old/);
  assert.doesNotMatch(group, /Title x1/);
  assert.match(ui.text(), /1 of 2 lanes done/);
  assert.match(group, /QA needs attention/);
  assert.match(group, /0123456789ab/);
  assert.match(group, /Tests failed/);
  assert.doesNotMatch(JSON.stringify(ui.get("Now column")), /Title n1/);
  assert.match(JSON.stringify(ui.get("Next column")), /Title x1/);
  const waiting = await mountTab({
    sections: [
      {
        project: projects[0],
        latest: {
          ...latest,
          milestones: [{ ...milestone, status: "check_in", waitingState: "operator_conversation" }],
        },
        saved,
      },
    ],
  });
  assert.match(waiting.ui.text(), /Waiting for planner conversation/);
  assert.doesNotMatch(waiting.ui.text(), /Approve release/);
});

void test("2005 mounted Rust-wire regression: PlanningTab reads PlanningStatusTask and PlanningActivityTask from Rust wire", async () => {
  const { readFileSync } = await import("node:fs");
  const { createRustBoardTransport, rustProjectActivity } =
    await import("../client/web/rust-board");
  const raw: unknown = JSON.parse(
    readFileSync(new URL("./fixtures/rust-task-order-rows.json", import.meta.url), "utf8"),
  );
  const rows = await createRustBoardTransport(async () => Response.json(raw)).list(
    new AbortController().signal,
  );
  const fixtureProject: Project = {
    ...project("alpha"),
    key: "board-fixture",
    name: "board-fixture",
    repositories: [{ origin: "example/board-fixture", path: "/board-fixture" }],
    primary: { origin: "example/board-fixture", path: "/board-fixture" },
  };
  const idleProject = project("idle");
  const rustProjects = [fixtureProject, idleProject];
  const openCount = rows.filter((row) => row.phase !== "done" && row.phase !== "cancelled").length;
  const tasks: Array<PlanningStatusTask & PlanningActivityTask> = rows.map((row) => {
    const atMs = row.latestEventAtMs ?? row.stateSinceMs ?? row.lifecycle.admittedAtMs;
    return {
      id: row.identity.id,
      phase: row.phase,
      repoPath: "",
      repository: row.identity.repository,
      updatedAt: atMs === null || atMs === undefined ? undefined : new Date(atMs).toISOString(),
    };
  });
  const { ui } = await mountTab({
    sections: [
      { project: fixtureProject, latest: { ...latest, project: "board-fixture" }, saved },
      { project: idleProject, latest: { ...latest, project: "idle", entries: [] }, saved },
    ],
    lanes: [],
    tasks,
    projectActivity: rustProjectActivity(rustProjects, rows, []),
  });
  try {
    const activeText = ui
      .get("Project row board-fixture")
      .children.map((node) => (typeof node === "string" ? node : JSON.stringify(node)))
      .join(" ");
    const idleText = ui
      .get("Project row idle")
      .children.map((node) => (typeof node === "string" ? node : JSON.stringify(node)))
      .join(" ");
    assert.match(activeText, new RegExp(`${openCount} tasks live`));
    assert.doesNotMatch(activeText, /No activity/);
    assert.match(idleText, /No recent activity/);
  } finally {
    ui.update(h("View", null));
  }
});
