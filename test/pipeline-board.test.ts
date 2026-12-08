import { taskPhaseSchema } from "../shared/schema/task-phase";
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { mount, required, useNativeStubs } from "./support/render";
import { rustTaskCard } from "./support/rust-task-card";
import {
  pipelineBoard,
  pipelineColumn,
  pipelineColumns,
  pipelinePhaseColumn,
  triageKind,
  triagePage,
  triagePageSize,
  triageStatus,
} from "../shared/pipeline-board";

useNativeStubs();
type ListModule = typeof import("../client/board/inbox-list");
let RustListRows: ListModule["RustListRows"];
const load = async () => {
  RustListRows ??= (await import("../client/board/inbox-list")).RustListRows;
};
const c = new Proxy(
  { surface0: "#000000" },
  {
    get: (target, key) => (key in target ? target[key as keyof typeof target] : "#000000"),
  },
) as never;

/** Mounts a list and unmounts it when the test ends, so its age tick stops. */
function mountList(t: { after(fn: () => void): void }, element: React.ReactElement[]) {
  const tree = mount(element as never);
  t.after(() => tree.update(React.createElement("View", null)));
  return tree;
}

type Input = Parameters<typeof pipelineBoard>[0];
const repo = { origin: "owner/app", path: "/app" };
const project = {
  key: "app",
  name: "App",
  version: 1,

  repositories: [repo],
  primary: repo,
  drain: null,
};
const lane = (key: string) => ({
  key,
  title: key,
  aim: "Aim",
  status: "active",
  repositories: [repo],
  recentOutcomes: [],
});
const task = (id: string, lanes: string[], phase = "queued") => ({
  id,
  title: id,
  lanes,
  phase,
  repository: repo.origin,
  repoPath: repo.path,
});
const lead = (id: string, lanes: string[]) => ({
  id,
  title: id,
  state: "open",
  lanes,
  repositories: [repo],
  tags: [],
  targets: [],
  body: "Body",
  version: 1,
});
function boardInput(extra: Partial<Input> = {}): Input {
  return {
    projects: [project],
    selection: ["app"],
    leads: [],
    tasks: [],
    ...extra,
  };
}
function board(extra: Partial<Input> = {}) {
  return pipelineBoard(boardInput(extra));
}
const all = (view: ReturnType<typeof board>) =>
  pipelineColumns.flatMap((name) => view.cards[name]).map((card) => card.id);

test("026 columns fold papercuts into Triage; Spec 032 puts Decisions ahead of Attention", () => {
  assert.deepEqual(
    [...pipelineColumns],
    ["Triage", "Decisions", "Attention", "Queued", "Working", "Review", "Closing"],
  );
});

test("026-13 every task phase lands in its mapped column; done and cancelled leave the board", () => {
  // Enumerate the phase enum so a new phase cannot fall through silently.
  const phases = [...taskPhaseSchema.options].sort();
  assert.deepEqual(phases, [
    "awaiting_review",
    "blocked",
    "cancelled",
    "changes_requested",
    "closing",
    "dispatching",
    "done",
    "error",
    "merging",
    "needs_attention",
    "queued",
    "report_ready",
    "reviewing",
    "syncing",
    "verifying",
    "working",
  ]);
  assert.deepEqual(Object.fromEntries(phases.map((phase) => [phase, pipelinePhaseColumn(phase)])), {
    awaiting_review: "Review",
    blocked: "Attention",
    cancelled: "Closing",
    changes_requested: "Working",
    closing: "Closing",
    report_ready: "Review",
    dispatching: "Working",
    done: "Closing",
    error: "Attention",
    merging: "Closing",
    needs_attention: "Attention",
    queued: "Queued",
    reviewing: "Review",
    syncing: "Closing",
    verifying: "Closing",
    working: "Working",
  });
  assert.equal(
    pipelineColumn({ kind: "lead", id: "lead", lanes: [], value: {} as never }),
    "Triage",
  );
  const live = phases.filter((phase) => phase !== "done" && phase !== "cancelled");
  const single = board({
    tasks: live.map((phase) => task(phase, [], phase)) as Input["tasks"],
  }).cards;
  assert.deepEqual(single.Attention.map((card) => card.id).sort(), [
    "blocked",
    "error",
    "needs_attention",
  ]);
  assert.deepEqual(
    single.Queued.map((card) => card.id),
    ["queued"],
  );
  assert.deepEqual(single.Working.map((card) => card.id).sort(), [
    "changes_requested",
    "dispatching",
    "working",
  ]);
  assert.deepEqual(single.Review.map((card) => card.id).sort(), [
    "awaiting_review",
    "report_ready",
    "reviewing",
  ]);
  assert.deepEqual(single.Closing.map((card) => card.id).sort(), [
    "closing",
    "merging",
    "syncing",
    "verifying",
  ]);
  const finished = board({
    tasks: [task("finished", [], "done"), task("dropped", [], "cancelled")] as Input["tasks"],
  });
  assert.deepEqual(all(finished), [], "finished and cancelled tasks leave the board");
  assert.deepEqual(Object.values(finished.counts), [0, 0, 0, 0, 0, 0, 0]);
});

test("the board is one set of columns: each card once whatever its lane count, lanes kept on the card", () => {
  // Tom, 2026-11-08: the swim-lane view is retired; the board never splits by lane.
  const view = board({
    leads: [
      lead("lead", ["first", "second"]),
      { ...lead("cut", ["first", "second"]), tags: ["papercut"] },
    ] as unknown as Input["leads"],
    tasks: [task("shared", ["first", "second"]), task("unlaned", [])] as Input["tasks"],
  });
  assert.deepEqual(all(view).sort(), ["cut", "lead", "shared", "unlaned"]);
  assert.equal(view.cards.Triage.length, 2);
  assert.equal(view.counts.Queued, 2, "a task in two lanes counts once");
  assert.deepEqual(view.cards.Queued.find((card) => card.id === "shared")!.lanes, [
    "first",
    "second",
  ]);
  assert.deepEqual(Object.keys(view.counts), [...pipelineColumns]);
});

test("Spec 027 #11 retired 2026-11-22: All projects shows every project's work, with no parked exclusion", () => {
  const tasks = [
    task("running", ["first"], "working"),
    {
      ...task("blocked", ["first"], "blocked"),
      held: false,
      resolution: { attention: false },
    },
    {
      ...task("held", ["first"], "queued"),
      held: true,
      resolution: { attention: false },
    },
  ] as Input["tasks"];
  const everyone = board({ projects: [project], selection: [], tasks });
  assert.deepEqual(
    everyone.cards.Working.map((card) => card.id),
    ["running"],
  );
  assert.deepEqual(
    everyone.cards.Attention.map((card) => card.id),
    ["blocked"],
  );
  assert.deepEqual(
    everyone.cards.Queued.map((card) => card.id),
    ["held"],
  );
  const selected = board({ projects: [project], selection: ["app"], tasks });
  assert.deepEqual(
    selected.cards.Working.map((card) => card.id),
    ["running"],
  );
  assert.deepEqual(
    selected.cards.Attention.map((card) => card.id),
    ["blocked"],
  );
});
test("026-12 the pipeline has no Done column, and finished or cancelled tasks leave it", () => {
  // Tom, 2026-09-27: "We don't need the Done column in Pipeline view".
  const view = board({
    tasks: [
      task("live", ["first"], "queued"),
      task("finished", ["first"], "done"),
      task("dropped", ["first"], "cancelled"),
    ] as Input["tasks"],
  });
  assert.ok(!(view.counts as Record<string, number>).Done);
  assert.deepEqual(all(view), ["live"]);
});

test("026-14b two selected projects share one pipeline; none means all", () => {
  const otherRepo = { origin: "owner/other", path: "/other" },
    thirdRepo = { origin: "owner/third", path: "/third" };
  const otherProject = {
    key: "other",
    name: "Other",
    version: 1,

    repositories: [otherRepo],
    primary: otherRepo,
    drain: null,
  };
  const thirdProject = {
    key: "third-project",
    name: "Third",
    version: 1,

    repositories: [thirdRepo],
    primary: thirdRepo,
    drain: null,
  };
  const tasks = [
    task("app-task", ["first"]),
    {
      ...task("other-task", ["third"]),
      repository: otherRepo.origin,
      repoPath: otherRepo.path,
    },
    {
      ...task("third-task", ["fourth"]),
      repository: thirdRepo.origin,
      repoPath: thirdRepo.path,
    },
  ] as Input["tasks"];
  const input = {
    projects: [project, otherProject, thirdProject],
    tasks,
  };
  assert.deepEqual(
    board({ ...input, selection: ["app", "other"] }).cards.Queued.map((card) => card.id),
    ["app-task", "other-task"],
  );
  assert.deepEqual(
    board({ ...input, selection: ["app"] }).cards.Queued.map((card) => card.id),
    ["app-task"],
  );
  assert.deepEqual(
    board({ ...input, selection: [] }).cards.Queued.map((card) => card.id),
    ["app-task", "other-task", "third-task"],
  );
});

test("026-14b a saved selection naming a removed project shows all, as the other views do", () => {
  assert.deepEqual(
    board({
      selection: ["removed"],
      tasks: [task("live", ["first"])] as Input["tasks"],
    }).cards.Queued.map((card) => card.id),
    ["live"],
  );
  assert.deepEqual(
    board({
      selection: ["removed", "app"],
      tasks: [task("live", ["first"])] as Input["tasks"],
    }).cards.Queued.map((card) => card.id),
    ["live"],
  );
});

test("026-12 a lead promoted for one repository remains actionable for another", () => {
  const second = { origin: "owner/second", path: "/second" };
  const lead = {
    id: "multi",
    title: "Multi",
    state: "promoted",
    lanes: ["first"],
    repositories: [repo, second],
    targets: [{ kind: "task", repository: repo.origin, reference: "app#1" }],
  };
  assert.equal(
    required(
      board({ selection: [], leads: [lead] as unknown as Input["leads"] }).cards.Triage[0],
      "the triage card",
    ).id,
    "multi",
  );
});

const decision = (
  id: string,
  links: { tasks?: string[]; leads?: string[]; papercuts?: string[] },
  extra: Record<string, unknown> = {},
  project: { origin: string; path: string } = {
    origin: repo.origin,
    path: repo.path,
  },
) => ({
  id,
  version: 1,
  question: `Question ${id}`,
  context: null,
  options: [],
  recommendation: null,
  askedBy: { agentId: "agent-asker", project },
  links: {
    tasks: links.tasks ?? [],
    leads: links.leads ?? [],
    papercuts: links.papercuts ?? [],
  },
  status: "open",
  answer: null,
  withdrawal: null,
  supersededBy: null,
  delivery: null,
  createdAt: "2026-09-27T00:00:00.000Z",
  updatedAt: "2026-09-27T00:00:00.000Z",
  versions: [],
  stale: false,
  projectKey: null,
  askerLabel: "agent-asker",
  ...extra,
});

test("032 the decisions view sits ahead of Attention and holds agent decisions only", () => {
  const view = board({
    tasks: [
      task("live", ["first"]),
      { ...task("stuck", ["second"]), phase: "needs_attention" },
      {
        ...task("escalated", ["first"], "blocked"),
        resolution: { attention: true, mergedCommit: null, escalated: true },
      },
    ] as Input["tasks"],
    decisions: [decision("d1", { tasks: ["live"] }), decision("d2", {})] as Input["decisions"],
  });
  // Tom, 2026-09-29: Queue-raised work belongs in Attention, not the decisions column.
  assert.deepEqual(
    view.cards.Decisions.map((card) => card.id),
    ["d1", "d2"],
    "only agent decisions",
  );
  assert.deepEqual(
    view.cards.Decisions.map((card) => card.kind),
    ["decision", "decision"],
  );
  assert.equal(
    view.cards.Attention.map((card) => card.id).filter((id) => id === "stuck").length,
    1,
    "the raised task keeps its Attention card",
  );
  assert.equal(view.counts.Decisions, 2);
});

test("032 a decision carries the lanes of its linked tasks, leads and papercuts; an unlinked decision has none", () => {
  const view = board({
    leads: [
      lead("lead-1", ["first"]),
      { ...lead("cut-1", ["second"]), tags: ["papercut"] },
    ] as unknown as Input["leads"],
    tasks: [task("live", ["second"])] as Input["tasks"],
    decisions: [
      decision("d1", { tasks: ["live"], leads: ["lead-1"] }),
      decision("d2", {}),
      decision("d3", { papercuts: ["cut-1"] }),
    ] as Input["decisions"],
  });
  const lanesOf = (id: string) => view.cards.Decisions.find((card) => card.id === id)!.lanes.sort();
  assert.deepEqual(
    lanesOf("d1"),
    ["first", "second"],
    "a linked task's and lead's lanes carry the decision",
  );
  assert.deepEqual(lanesOf("d3"), ["second"], "a linked papercut's lanes carry the decision too");
  assert.deepEqual(lanesOf("d2"), [], "an unlinked decision has no lanes");
});

test("papercut decision links scope through tagged lead facts", () => {
  const other = { origin: "owner/other", path: "/other" };
  const otherProject = {
    key: "other",
    name: "Other",
    version: 1,

    repositories: [other],
    primary: other,
    drain: null,
  };
  const linked = {
    ...lead("cut-1", ["second"]),
    repositories: [other],
    tags: ["papercut"],
  };
  const view = board({
    projects: [project, otherProject],
    selection: ["other"],
    leads: [],
    linkedLeads: [linked] as Input["linkedLeads"],
    decisions: [decision("d", { papercuts: ["cut-1"] })] as Input["decisions"],
  });
  assert.deepEqual(
    view.cards.Decisions.map((card) => card.id),
    ["d"],
  );
  assert.deepEqual(required(view.cards.Decisions[0], "the decision card").lanes, ["second"]);
  const outside = board({
    projects: [project, otherProject],
    selection: ["app"],
    leads: [],
    linkedLeads: [linked] as Input["linkedLeads"],
    decisions: [decision("d", { papercuts: ["cut-1"] })] as Input["decisions"],
  });
  assert.equal(outside.cards.Decisions.length, 0);
});

test("032 decisions scope by their links, then by the asker's project, and answered ones leave the board", () => {
  const other = { origin: "owner/other", path: "/other" };
  const otherProject = {
    key: "other",
    name: "Other",
    version: 1,

    repositories: [other],
    primary: other,
    drain: null,
  };
  const inApp = decision("in-app", { tasks: ["live"] });
  const byAsker = decision("by-asker", {}, {});
  const answered = decision("answered", { tasks: ["live"] }, { status: "answered" });
  const rows = board({
    selection: ["app"],
    tasks: [task("live", ["first"])] as Input["tasks"],
    decisions: [inApp, byAsker, answered] as Input["decisions"],
  });
  assert.deepEqual(
    rows.cards.Decisions.map((card) => card.id),
    ["in-app", "by-asker"],
    "the asker's project is app, so the unlinked decision stays",
  );
  const stranger = decision("stranger", {}, {}, other);
  const filtered = board({
    selection: ["app"],
    tasks: [task("live", ["first"])] as Input["tasks"],
    decisions: [stranger] as Input["decisions"],
    projects: [project, otherProject],
  });
  assert.equal(filtered.cards.Decisions.length, 0, "another project's decision stays out");
  const unknown = decision("unknown", { tasks: ["missing"] });
  (unknown.askedBy as { project: unknown }).project = null;
  const unclaimed = board({
    selection: ["app"],
    tasks: [task("live", ["first"])] as Input["tasks"],
    decisions: [unknown] as Input["decisions"],
  });
  assert.deepEqual(
    unclaimed.cards.Decisions.map((card) => card.id),
    ["unknown"],
    "a decision no project can claim stays visible everywhere",
  );
});

test("032 General decisions stay visible under a project filter when linked tasks belong elsewhere", () => {
  const other = { origin: "owner/project-d", path: "/project-d" };
  const otherProject = {
    key: "project-d",
    name: "Project-D",
    version: 1,

    repositories: [other],
    primary: other,
    drain: null,
  };
  const general = decision("general", { tasks: ["project-d-task"] });
  (general.askedBy as { project: unknown }).project = null;
  const rows = board({
    selection: ["app"],
    projects: [project, otherProject],
    tasks: [
      {
        ...task("project-d-task", []),
        repository: other.origin,
        repoPath: other.path,
      },
    ] as Input["tasks"],
    decisions: [general] as Input["decisions"],
  });
  assert.deepEqual(
    rows.cards.Decisions.map((card) => card.id),
    ["general"],
  );
  assert.equal(
    rows.counts.Decisions,
    1,
    "the General decision stays countable with its linked project filtered out",
  );
});

test("032 a stale decision stays on the board, and the age label stays coarse", async () => {
  const rows = board({
    tasks: [task("live", ["first"])] as Input["tasks"],
    decisions: [decision("d1", { tasks: ["live"] }, { stale: true })] as Input["decisions"],
  });
  assert.equal(
    (required(rows.cards.Decisions[0], "the decision card").value as { stale: boolean }).stale,
    true,
    "stale decisions are shown, never hidden",
  );
  const { decisionAge, relativeAge } = await import("../shared/pipeline-board");
  const now = Date.parse("2026-09-29T12:00:00.000Z");
  // The numeric form the Rust card uses reads the same instants as the TypeScript age.
  for (const at of [
    "2026-09-29T11:59:01.000Z",
    "2026-09-29T11:00:00.001Z",
    "2026-09-29T11:00:00.000Z",
    "2026-09-28T12:00:00.000Z",
    "2026-09-30T00:00:00.000Z",
  ])
    assert.equal(relativeAge(Date.parse(at), now), decisionAge(at, now), at);
  assert.equal(decisionAge("2026-09-29T12:00:30.000Z", now), "just now");
  assert.equal(decisionAge("2026-09-29T11:30:00.000Z", now), "30m ago");
  assert.equal(decisionAge("2026-09-29T06:00:00.000Z", now), "6h ago");
  assert.equal(decisionAge("2026-09-27T06:00:00.000Z", now), "2d ago");
  assert.equal(
    decisionAge("2026-09-29T12:30:00.000Z", now + 60_000),
    "just now",
    "a future stamp never goes negative",
  );
});

test("long columns hold every card and the header counts them all", () => {
  const view = board({
    tasks: Array.from({ length: 300 }, (_, index) =>
      task(`bulk-${index}`, ["first"]),
    ) as Input["tasks"],
  });
  assert.equal(view.counts.Queued, 300);
  assert.equal(view.cards.Queued.length, 300, "no five-card cell: the column scrolls instead");
});

// 026-12a (one shared card and one list scroll) and 026-13 (no Lanes or QA destination) are
// rendered by card-list-paging and workspace-board; their source scans are retired.

test("026-15a inbox rows open their detail, and only a queued task offers the priority action", async (t) => {
  await load();
  const queued = rustTaskCard("task-001", "queued");
  const done = rustTaskCard("task-002", "done");
  const picked: string[] = [];
  const commands: string[] = [];
  const tree = mountList(t, [
    React.createElement(RustListRows, {
      key: "queue",
      c,
      view: "queue" as never,
      rust: {
        tasks: [queued, done],
        error: undefined,
        retry: () => {},
        selected: null,
        onSelect: (id: string) => picked.push(id),
        onCommand: (id: string) => commands.push(id),
        project: () => ({ name: "Orbit", key: "orbit", badge: null }),
        busy: false,
      },
    } as never),
  ] as never);
  assert.equal(tree.all(/^Promote /).length, 1, "only the queued task offers a priority action");
  tree.press(/^task-001$/);
  assert.deepEqual(picked, ["task-001"], "a row opens its detail");
  tree.press(/^Promote /);
  assert.deepEqual(commands, ["task-001"], "the queued task sends its priority command");
});

void test("2005 mounted Rust-wire regression: RustListRows renders BoardCard and ProgressStrip from captured Rust wire", async (t) => {
  await load();
  const { readFileSync } = await import("node:fs");
  const { createRustBoardTransport } = await import("../client/web/rust-board");
  const raw: unknown = JSON.parse(
    readFileSync(new URL("./fixtures/rust-task-order-rows.json", import.meta.url), "utf8"),
  );
  const rows = await createRustBoardTransport(async () => Response.json(raw)).list(
    new AbortController().signal,
  );
  const queueRows = rows.filter((task) => task.phase === "queued");
  assert.ok(queueRows.length >= 2);
  const picked: string[] = [];
  const tree = mountList(t, [
    React.createElement(RustListRows, {
      key: "rust-queue",
      c,
      view: "queue",
      column: "queue",
      rust: {
        tasks: queueRows,
        error: undefined,
        retry: () => {},
        selected: null,
        onSelect: (id: string) => picked.push(id),
        project: () => ({ name: "Board fixture", key: "board-fixture", badge: null }),
        busy: false,
      },
    }),
  ]);
  assert.match(tree.text(), /Needs task/);
  assert.match(tree.text(), /Queued · permission/);
  assert.match(tree.text(), /Held queued task/);
  assert.match(tree.text(), /Promoted/);
  assert.ok(tree.query(/Progress: Queued/), "ProgressStrip renders Rust lifecycle steps");
  tree.press("#1, Needs task");
  assert.deepEqual(picked, ["captured-needs"]);
});

void test("2005 mounted Rust-wire regression: TaskCard and pipelineBoard consume Rust-wire projections", async (t) => {
  await load();
  const { readFileSync } = await import("node:fs");
  const { createRustBoardTransport } = await import("../client/web/rust-board");
  const { BoardCardVariantContext, TaskCard } = await import("../client/board/cards");
  const raw: unknown = JSON.parse(
    readFileSync(new URL("./fixtures/rust-task-order-rows.json", import.meta.url), "utf8"),
  );
  const rows = await createRustBoardTransport(async () => Response.json(raw)).list(
    new AbortController().signal,
  );
  type PipelineTaskArg = NonNullable<Parameters<typeof pipelineBoard>[0]["tasks"]>[number];
  type TaskCardSummary = Parameters<typeof TaskCard>[0]["task"];
  const pipelineTasks: PipelineTaskArg[] = rows.map((task) => ({
    id: task.identity.id,
    phase: task.phase,
    repoPath: "/board-fixture",
    repository: task.identity.repository,
    lanes: task.lanes ?? [],
    held: Boolean(task.hold),
    hold: task.hold ? { since: null } : undefined,
    holdKind: task.hold ? (task.phase === "queued" ? "dispatch" : "merge") : undefined,
    reason: task.hold?.reason ?? task.stateLabel,
    resolution: { attention: task.attention === "attention" },
  }));
  const fixtureRepo = { origin: "example/board-fixture", path: "/board-fixture" };
  const projectedBoard = pipelineBoard({
    projects: [
      {
        ...project,
        key: "board-fixture",
        name: "Board fixture",
        repositories: [fixtureRepo],
        primary: fixtureRepo,
      },
    ],
    selection: [],
    leads: [],
    tasks: pipelineTasks,
    decisions: [],
  });
  assert.deepEqual(
    projectedBoard.cards.Queued.map((card) => card.id),
    ["captured-needs", "captured-queue", "captured-heldQueue"],
  );
  assert.deepEqual(
    projectedBoard.cards.Working.map((card) => card.id),
    ["captured-working"],
  );
  assert.deepEqual(
    projectedBoard.cards.Review.map((card) => card.id),
    ["captured-review"],
  );
  assert.deepEqual(
    projectedBoard.cards.Closing.map((card) => card.id),
    ["captured-merging", "captured-closing"],
  );
  const toSummary = (task: (typeof rows)[number]): TaskCardSummary => ({
    id: task.identity.id,
    title: task.title ?? task.identity.reference,
    repoPath: "/board-fixture",
    number: task.number ?? null,
    reference: task.reference ?? task.identity.reference,
    entrypoint: "worker",
    phase: task.phase,
    reason: task.hold?.reason ?? task.stateLabel,
    held: Boolean(task.hold),
    holdKind: task.hold ? (task.phase === "queued" ? "dispatch" : "merge") : undefined,
    hold: task.hold
      ? {
          owner: task.hold.by ?? "operator",
          reason: task.hold.reason,
          since: null,
        }
      : undefined,
    resolution: { attention: task.attention === "attention" },
  });
  const needs = required(
    rows.find((row) => row.identity.id === "captured-needs"),
    "captured needs row",
  );
  const heldQueue = required(
    rows.find((row) => row.identity.id === "captured-heldQueue"),
    "captured held queue row",
  );
  const picked: string[] = [];
  const tree = mountList(t, [
    React.createElement(
      BoardCardVariantContext.Provider,
      { key: "rows", value: "row" },
      React.createElement(TaskCard, {
        task: toSummary(needs),
        selected: false,
        onPress: () => picked.push(needs.identity.id),
        c,
        projectLabel: "Board fixture",
      }),
      React.createElement(TaskCard, {
        task: toSummary(heldQueue),
        selected: false,
        onPress: () => picked.push(heldQueue.identity.id),
        c,
        projectLabel: "Board fixture",
      }),
    ),
  ]);
  const text = tree.text();
  assert.match(text, /#001/);
  assert.match(text, /Needs task/);
  assert.match(text, /#003/);
  assert.match(text, /Held queued task/);
  assert.match(text, /Dispatch held/);
  assert.match(
    String(tree.get(/^Board fixture, Needs task/).props.accessibilityLabel),
    /Queued · permission/,
  );
  assert.match(
    String(tree.get(/^Board fixture, Held queued task/).props.accessibilityLabel),
    /Held for fixture/,
  );
  tree.press(/^Board fixture, Needs task/);
  assert.deepEqual(picked, ["captured-needs"]);
});

test("032 a linked promoted lead outside the card set places its decision through link facts alone", () => {
  const promoted = { id: "promoted-1", lanes: ["first"], repositories: [repo] };
  const view = board({
    leads: [lead("lead-1", ["second"])] as unknown as Input["leads"],
    linkedLeads: [promoted] as Input["linkedLeads"],
    decisions: [
      decision("d1", { leads: ["promoted-1"] }),
      decision("d2", { leads: ["lead-1"] }),
    ] as Input["decisions"],
  });
  assert.deepEqual(
    view.cards.Decisions.map((card) => [card.id, card.lanes]),
    [
      ["d1", ["first"]],
      ["d2", ["second"]],
    ],
    "a fully promoted lead's lanes still carry its decision",
  );
  assert.deepEqual(
    view.cards.Triage.map((card) => card.id),
    ["lead-1"],
    "link facts never become Triage cards",
  );
});

test("Triage cards: one state line per lead or papercut, operator order, and pages of eight", () => {
  const card = (id: string, patch: Record<string, unknown>) => ({
    id,
    title: id,
    state: "open",
    lanes: [],
    repositories: [repo],
    preview: "What happened … Impact …",
    papercutArea: null,
    tags: [],
    version: 1,
    check: null,
    approved: false,
    targets: [],
    ...patch,
  });
  const cut = card("old-cut", { tags: ["papercut"], papercutArea: "board" });
  const idle = card("idle-lead", { tags: ["idea"] });
  const approvable = card("checked-lead", {
    tags: ["idea"],
    check: { ok: true },
  });
  const approved = card("approved-lead", {
    tags: ["idea"],
    check: { ok: true },
    approved: true,
  });
  const promoted = card("promoted-lead", {
    tags: ["idea"],
    state: "promoted",
    check: { ok: false },
    approved: true,
    targets: [{ kind: "task", repository: repo.origin }],
  });
  const shuffled = [cut, idle, approved, approvable];
  const triage = board({ leads: shuffled as unknown as Input["leads"] }).cards.Triage;
  assert.deepEqual(
    triage.map((item) => item.id),
    ["checked-lead", "idle-lead", "approved-lead", "old-cut"],
    "checked leads first, approved leads next, papercuts last; ties keep the board order",
  );
  // The row's status line (nucleus#1515): the state in words, then one detail.
  const line = (lead: unknown) => {
    const status = triageStatus(lead as never);
    return [status.state, status.detail].filter(Boolean).join(" · ");
  };
  assert.equal(line(approvable), "Checked · awaiting approval");
  assert.equal(line(idle), "Unchecked · awaiting a check");
  assert.equal(line(approved), "Approved · awaiting promotion");
  assert.equal(line(promoted), "Promoted");
  assert.equal(
    line(card("failed", { tags: ["idea"], check: { ok: false } })),
    "Checks failed · brief needs revising",
  );
  // A failed recheck can keep an earlier approval; the failed check still wins.
  assert.equal(
    line(
      card("rechecked", {
        tags: ["idea"],
        check: { ok: false },
        approved: true,
      }),
    ),
    "Checks failed · brief needs revising",
  );
  assert.equal(line(cut), "Open · board");
  assert.equal(line(card("no-area", { tags: ["papercut"] })), "Open");
  assert.equal(triageKind(cut as never), "papercut");
  assert.equal(triageKind(idle as never), "lead");
  const many = Array.from({ length: 30 }, (_, index) =>
    card(`cut-${index}`, { tags: ["papercut"] }),
  );
  const page = triagePage(many, triagePageSize);
  assert.equal(page.visible.length, 25, "the first page holds twenty-five cards");
  assert.equal(page.hidden, 5, 'the rest wait behind the "…and N more" card');
  assert.equal(triagePage(many, triagePageSize * 2).hidden, 0, "the next page shows the rest");
  assert.equal(
    triagePage(many.slice(0, 3), triagePageSize).hidden,
    0,
    "a short column has no overflow card",
  );
});
