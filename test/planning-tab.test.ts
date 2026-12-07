import type { LaneView } from "../shared/schema/lanes";
import type { Lead } from "../shared/schema/leads";
import type { Project } from "../shared/schema/projects";
import type { ProjectPlan } from "../shared/schema/plans";
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  planningPlan,
  reorderPlan,
  movePlan,
  projectPlanningCounts,
  roadmapView,
} from "../shared/planning-tab";

const entry = (lane: string, horizon: "now" | "next" | "later" = "now") => ({
  lane,
  note: "",
  horizon,
});
const plan = (
  version: number,
  entries: ProjectPlan["entries"],
): ProjectPlan => ({
  project: "app",
  version,
  entries,
  author: null,
  createdAt: null,
});

test("Planning groups the current plan even when the saved-membership read lags", () => {
  const latest = plan(1, [
    entry("first"),
    entry("second", "later"),
    entry("joined"),
  ]);
  assert.deepEqual(
    planningPlan(latest, plan(1, latest.entries.slice(0, 2)), [
      "first",
      "second",
      "joined",
      "not-planned",
    ]),
    {
      now: [entry("first"), entry("joined")],
      next: [],
      later: [entry("second", "later")],
      unplanned: [entry("not-planned", "later")],
    },
  );
  assert.deepEqual(planningPlan(latest, plan(0, [])).now, [
    entry("first"),
    entry("joined"),
  ]);
});

test("026-14 Planning tab reorders and moves lanes with their horizon", () => {
  const entries = [entry("first"), entry("second"), entry("third", "later")];
  assert.deepEqual(
    reorderPlan(entries, "second", -1).map((item) => item.lane),
    ["second", "first", "third"],
  );
  assert.deepEqual(reorderPlan(entries, "first", -1), entries);
  assert.deepEqual(movePlan(entries, "third", "now"), [
    entry("first"),
    entry("second"),
    entry("third"),
  ]);
  assert.deepEqual(movePlan(entries, "first", "later"), [
    entry("second"),
    entry("third", "later"),
    entry("first", "later"),
  ]);
});

// The plan, lane pane and lane modal are rendered in lane-finder-ui and lane-drain-ui.

test("026-14 Planning projects show live tasks and open leads", () => {
  const repo = { origin: "owner/app", path: "/app" };
  const project = {
    key: "app",
    name: "App",
    repositories: [repo],
    primary: repo,
  };
  const counts = projectPlanningCounts(
    project as Parameters<typeof projectPlanningCounts>[0],
    [
      { repository: repo.origin, repoPath: repo.path, phase: "working" },
      { repository: repo.origin, repoPath: repo.path, phase: "done" },
    ] as Parameters<typeof projectPlanningCounts>[1],
    [
      { id: "l1", title: "L1", state: "open", lanes: [], repositories: [repo] },
      {
        id: "l2",
        title: "L2",
        state: "promoted",
        lanes: [],
        repositories: [repo],
      },
    ] as Parameters<typeof projectPlanningCounts>[2],
  );
  assert.deepEqual(counts, { tasks: 1, leads: 1 });
});

test("041-1 roadmap view splits bands, counts tasks, leads and activity, and keeps the Drained flag empty", () => {
  const lane = (key: string, live: number, done: number) =>
    ({
      key,
      title: `T ${key}`,
      aim: `Aim ${key}`,
      liveByPhase: { working: live },
      terminalCount: done,
      lastActivityAt: "2026-10-02T10:00:00Z",
    }) as unknown as LaneView;
  const lead = (id: string, laneKey: string, state = "open") =>
    ({ id, state, lanes: [laneKey] }) as unknown as Lead;
  const view = roadmapView({
    entries: [
      { ...entry("a"), doneWhen: "Ships" },
      entry("b"),
      entry("c", "next"),
      { ...entry("d", "later"), doneWhen: "x" },
    ],
    unplanned: [entry("u")],
    done: [
      { ...entry("old"), status: "done", closedAt: "2026-09-01T00:00:00Z" },
      {
        ...entry("new"),
        status: "abandoned",
        closedAt: "2026-10-01T00:00:00Z",
      },
    ],
    lanes: [
      lane("a", 2, 5),
      lane("b", 0, 0),
      lane("c", 1, 1),
      lane("d", 0, 0),
      lane("u", 0, 0),
    ],
    leads: [lead("l1", "a"), lead("l2", "a", "promoted"), lead("l3", "c")],
  });
  assert.deepEqual(
    [
      view.now.map((s) => s.lane),
      view.next.map((s) => s.lane),
      view.later.map((s) => s.lane),
    ],
    [["a", "b"], ["c"], ["d"]],
  );
  assert.deepEqual(
    [
      view.now[0].tasksLive,
      view.now[0].tasksDone,
      view.now[0].openLeads,
      view.now[0].lastActivityAt,
    ],
    [2, 5, 1, "2026-10-02T10:00:00Z"],
  );
  assert.deepEqual(
    view.now.map((s) => s.doneWhenMissing),
    [false, true],
    "a now step without doneWhen is marked",
  );
  assert.equal(view.next[0].doneWhenMissing, true);
  assert.equal(view.later[0].doneWhenMissing, false);
  assert.deepEqual(
    view.done.map((d) => d.lane),
    ["new", "old"],
    "newest close first",
  );
  assert.deepEqual(
    view.unplanned.map((s) => s.lane),
    ["u"],
  );
  assert.ok(
    [...view.now, ...view.next, ...view.later, ...view.unplanned].every(
      (s) => s.drained === null,
    ),
  );
});

test("041-3 moves between Next and Now change the horizon", () => {
  const entries = [entry("a"), entry("b", "next"), entry("c", "later")];
  assert.deepEqual(
    movePlan(entries, "b", "now").map((e) => [e.lane, e.horizon]),
    [
      ["a", "now"],
      ["b", "now"],
      ["c", "later"],
    ],
  );
  assert.deepEqual(
    movePlan(entries, "a", "next").map((e) => [e.lane, e.horizon]),
    [
      ["b", "next"],
      ["a", "next"],
      ["c", "later"],
    ],
  );
  assert.deepEqual(
    reorderPlan([entry("x", "next"), entry("y", "next")], "y", -1).map(
      (e) => e.lane,
    ),
    ["y", "x"],
  );
});

test("865 a draft is stale once the plan moves past its version; reapply keeps its horizons and drops lanes the plan no longer has", async () => {
  const { planDraftStale, rebaseDraft, sameOrder } = await import(
    "../shared/planning-tab"
  );
  assert.equal(planDraftStale(4, plan(4, [])), false);
  assert.equal(planDraftStale(4, plan(5, [])), true);
  assert.equal(planDraftStale(4, undefined), false);
  assert.equal(
    sameOrder(
      [entry("a"), entry("b", "later")],
      [entry("a"), entry("b", "later")],
    ),
    true,
  );
  assert.equal(
    sameOrder(
      [entry("a"), entry("b", "later")],
      [entry("b", "later"), entry("a")],
    ),
    false,
    "order matters",
  );
  assert.equal(
    sameOrder([entry("a")], [entry("a", "later")]),
    false,
    "a horizon change is a change",
  );
  const base = [
    { ...entry("a"), note: "new note", doneWhen: "new done" },
    entry("c", "later"),
    entry("d", "later"),
  ];
  const draft = [entry("c", "now"), entry("gone"), entry("a", "next")];
  assert.deepEqual(
    rebaseDraft(draft, base),
    [{ ...base[1], horizon: "now" }, { ...base[0], horizon: "next" }, base[2]],
    "draft order and horizons win, the newer note and completion condition come along, and new lanes follow",
  );
});
