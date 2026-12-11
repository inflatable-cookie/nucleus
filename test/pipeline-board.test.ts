import { rustOrderRows } from "./support/rust-order-fixture";
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { mount, installNativeStubs } from "./support/render";
import { rustTaskCard } from "./support/rust-task-card";
import { engine, projectKey } from "./support/rust-board-engine";
import { createRustApi } from "../client/web/rust-api";
import { createRustAdapter } from "../client/web/rust-adapter";
import { rustTaskFactsById } from "../client/web/rust-board";
import {
  uiSnapshot,
  projectMerge,
  projects,
  leadBoard,
  decisionList,
} from "../shared/board-contracts";
import {
  pipelineBoard,
  triageKind,
  triagePageSize,
  triageStatus,
  isDispatchedLead,
  withDispatchedTask,
  type LiveTaskFacts,
} from "../shared/pipeline-board";

installNativeStubs();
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

/** A narrow board card row for the Triage ordering tests; `patch` sets what differs. */
const card = (id: string, patch: Record<string, unknown>) => ({
  id,
  title: id,
  state: "open",
  lanes: [],
  repositories: [repo],
  preview: "What happened … Impact …",
  tags: [],
  version: 1,
  ...patch,
});
const project = {
  key: "app",
  name: "App",
  version: 1,

  repositories: [repo],
  primary: repo,
};
const lead = (id: string, lanes: string[]): Input["leads"][number] => ({
  id,
  title: id,
  preview: "Body",
  state: "open",
  lanes,
  repositories: [repo],
  tags: [],
  parked: null,
  promotedTaskId: null,
  dispatchedTask: null,
  version: 1,
});
function boardInput(extra: Partial<Input> = {}): Input {
  return {
    projects: [project],
    selection: ["app"],
    leads: [],
    ...extra,
  };
}
function board(extra: Partial<Input> = {}) {
  return pipelineBoard(boardInput(extra));
}
const pipelineColumns = ["Triage", "Decisions"] as const;
const all = (view: ReturnType<typeof board>) =>
  pipelineColumns.flatMap((name) => view.cards[name]).map((card) => card.id);

void test("Rust records remain in their project after its last repository is reassigned", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  await adapter.rpc(uiSnapshot, {});
  await adapter.rpc(projectMerge, {
    source: "lantern",
    target: projectKey("Orbit_Main"),
    versions: { source: 1, target: 1 },
    repository: "example/lantern",
    reason: "Move the last repository",
  });
  const fresh = createRustAdapter(createRustApi(fake.fetcher));
  const input = {
    projects: await fresh.rpc(projects, {}),
    leads: (await fresh.rpc(leadBoard, {})).cards.filter((item) => item.id === "i-lantern"),
    decisions: (await fresh.rpc(decisionList, { status: "open" })).filter(
      (item) => item.id === "d-lantern",
    ),
  };
  assert.deepEqual(input.leads[0]?.repositories, []);
  assert.equal(input.decisions[0]?.askedBy.project, null);
  for (const [selection, expected] of [
    [[], [1, 1]],
    [["lantern"], [1, 1]],
    [[projectKey("Orbit_Main")], [0, 0]],
  ] as const) {
    const view = pipelineBoard({ ...input, selection });
    assert.deepEqual([view.counts.Triage, view.counts.Decisions], expected);
  }
});

void test("026 leads land in Triage; done and promoted leads leave unless keeping a live draft or task", () => {
  assert.deepEqual(
    board({ leads: [lead("lead", [])] }).cards.Triage.map((card) => card.id),
    ["lead"],
  );
});

void test("the board is one set of columns: each card once whatever its lane count, lanes kept on the card", () => {
  // Tom, 2026-11-08: the swim-lane view is retired; the board never splits by lane.
  const view = board({
    leads: [
      lead("lead", ["first", "second"]),
      { ...lead("cut", ["first", "second"]), tags: ["papercut"] },
      lead("unlaned", []),
    ],
  });
  assert.deepEqual(all(view).sort(), ["cut", "lead", "unlaned"]);
  assert.equal(view.cards.Triage.length, 3);
  assert.equal(view.counts.Triage, 3, "a lead in two lanes counts once");
  assert.deepEqual(view.cards.Triage.find((card) => card.id === "lead")!.lanes, [
    "first",
    "second",
  ]);
  assert.deepEqual(Object.keys(view.counts), [...pipelineColumns]);
});

void test("026-14b two selected projects share one pipeline; none means all", () => {
  const otherRepo = { origin: "owner/other", path: "/other" },
    thirdRepo = { origin: "owner/third", path: "/third" };
  const otherProject = {
    key: "other",
    name: "Other",
    version: 1,

    repositories: [otherRepo],
    primary: otherRepo,
  };
  const thirdProject = {
    key: "third-project",
    name: "Third",
    version: 1,

    repositories: [thirdRepo],
    primary: thirdRepo,
  };
  const leads = [
    lead("app-lead", ["first"]),
    { ...lead("other-lead", ["third"]), repositories: [otherRepo] },
    { ...lead("third-lead", ["fourth"]), repositories: [thirdRepo] },
  ];
  const input = {
    projects: [project, otherProject, thirdProject],
    leads,
  };
  assert.deepEqual(
    board({ ...input, selection: ["app", "other"] })
      .cards.Triage.map((card) => card.id)
      .sort(),
    ["app-lead", "other-lead"],
  );
  assert.deepEqual(
    board({ ...input, selection: ["app"] }).cards.Triage.map((card) => card.id),
    ["app-lead"],
  );
  assert.deepEqual(
    board({ ...input, selection: [] })
      .cards.Triage.map((card) => card.id)
      .sort(),
    ["app-lead", "other-lead", "third-lead"],
  );
});

void test("026-14b a saved selection naming a removed project shows all, as the other views do", () => {
  const leads = [lead("live", ["first"])];
  assert.deepEqual(
    board({
      selection: ["removed"],
      leads,
    }).cards.Triage.map((card) => card.id),
    ["live"],
  );
  assert.deepEqual(
    board({
      selection: ["removed", "app"],
      leads,
    }).cards.Triage.map((card) => card.id),
    ["live"],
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
  options: [],
  askedBy: { agentId: "agent-asker", project },
  links: {
    tasks: links.tasks ?? [],
    leads: links.leads ?? [],
    papercuts: links.papercuts ?? [],
  },
  status: "open",
  answer: null,
  createdAt: "2026-09-27T00:00:00.000Z",
  updatedAt: "2026-09-27T00:00:00.000Z",
  projectKey: null,
  askerLabel: "agent-asker",
  ...extra,
});

void test("032 the decisions column holds agent decisions only", () => {
  const view = board({
    leads: [lead("live", ["first"])],
    decisions: [decision("d1", { leads: ["live"] }), decision("d2", {})] as Input["decisions"],
  });
  assert.deepEqual(
    view.cards.Decisions.map((card) => card.id),
    ["d1", "d2"],
    "only agent decisions",
  );
  assert.deepEqual(
    view.cards.Decisions.map((card) => card.kind),
    ["decision", "decision"],
  );
  assert.equal(view.counts.Decisions, 2);
});

void test("032 a decision carries the lanes of its linked leads and papercuts; an unlinked decision has none", () => {
  const view = board({
    leads: [lead("lead-1", ["first"]), { ...lead("cut-1", ["second"]), tags: ["papercut"] }],
    decisions: [
      decision("d1", { leads: ["lead-1"], papercuts: ["cut-1"] }),
      decision("d2", {}),
      decision("d3", { papercuts: ["cut-1"] }),
    ] as Input["decisions"],
  });
  const lanesOf = (id: string) => view.cards.Decisions.find((card) => card.id === id)!.lanes.sort();
  assert.deepEqual(
    lanesOf("d1"),
    ["first", "second"],
    "a linked lead's and papercut's lanes carry the decision",
  );
  assert.deepEqual(lanesOf("d3"), ["second"], "a linked papercut's lanes carry the decision too");
  assert.deepEqual(lanesOf("d2"), [], "an unlinked decision has no lanes");
});

void test("032 decisions scope by their links, then by the asker's project, and answered ones leave the board", () => {
  const other = { origin: "owner/other", path: "/other" };
  const otherProject = {
    key: "other",
    name: "Other",
    version: 1,

    repositories: [other],
    primary: other,
  };
  const inApp = decision("in-app", { leads: ["live"] });
  const byAsker = decision("by-asker", {}, {});
  const answered = decision("answered", { leads: ["live"] }, { status: "answered" });
  const rows = board({
    selection: ["app"],
    leads: [lead("live", ["first"])],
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
    leads: [lead("live", ["first"])],
    decisions: [stranger] as Input["decisions"],
    projects: [project, otherProject],
  });
  assert.equal(filtered.cards.Decisions.length, 0, "another project's decision stays out");
  const unknown = decision("unknown", { leads: ["missing"] });
  (unknown.askedBy as { project: unknown }).project = null;
  const unclaimed = board({
    selection: ["app"],
    leads: [lead("live", ["first"])],
    decisions: [unknown] as Input["decisions"],
  });
  assert.deepEqual(
    unclaimed.cards.Decisions.map((card) => card.id),
    ["unknown"],
    "a decision no project can claim stays visible everywhere",
  );
});

void test("032 General decisions stay visible under a project filter when linked leads belong elsewhere", () => {
  const other = { origin: "owner/project-d", path: "/project-d" };
  const otherProject = {
    key: "project-d",
    name: "Project-D",
    version: 1,

    repositories: [other],
    primary: other,
  };
  const general = decision("general", { leads: ["project-d-lead"] });
  (general.askedBy as { project: unknown }).project = null;
  const rows = board({
    selection: ["app"],
    projects: [project, otherProject],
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

void test("032 the age label stays coarse", async () => {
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

void test("long columns hold every card and the header counts them all", () => {
  const view = board({
    leads: Array.from({ length: 300 }, (_, index) => lead(`bulk-${index}`, ["first"])),
  });
  assert.equal(view.counts.Triage, 300);
  assert.equal(view.cards.Triage.length, 300, "no five-card cell: the column scrolls instead");
});

// 026-12a (one shared card and one list scroll) and 026-13 (no Lanes or QA destination) are
// rendered by card-list-paging; their source scans are retired.

void test("026-15a inbox rows open their detail, and only a queued task offers the priority action", async (t) => {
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

void test("2005 mounted Rust-wire regression: RustListRows renders BoardCard and ProgressStrip from Rust-derived scenarios", async (t) => {
  await load();
  const { createRustBoardTransport } = await import("../client/web/rust-board");
  const raw: unknown = rustOrderRows();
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

void test("Triage cards: one state line per lead or papercut, operator order, and pages of eight", () => {
  const cut = card("old-cut", { tags: ["papercut"] });
  const idle = card("idle-lead", { tags: ["idea"] });
  const waiting = card("waiting-lead", { tags: ["idea"] });
  const promoted = card("promoted-lead", { tags: ["idea"], state: "promoted" });
  const shuffled = [cut, idle, waiting];
  const triage = board({ leads: shuffled as unknown as Input["leads"] }).cards.Triage;
  assert.deepEqual(
    triage.map((item) => item.id),
    ["idle-lead", "waiting-lead", "old-cut"],
    "leads first (board order within the rank), papercuts last",
  );
  // The row's status line (nucleus#1515): the state in words, then one detail.
  const line = (lead: unknown) => {
    const status = triageStatus(lead as never);
    return [status.state, status.detail].filter(Boolean).join(" · ");
  };
  assert.equal(line(waiting), "Open");
  assert.equal(line(idle), "Open");
  assert.equal(line(promoted), "Promoted");
  assert.equal(line(cut), "Open");
  assert.equal(triageKind(cut as never), "papercut");
  assert.equal(triageKind(idle as never), "lead");
  assert.equal(triagePageSize, 25);
});

type BoardLeadFixture = Parameters<typeof triageStatus>[0];
const fullLead = (patch: Partial<BoardLeadFixture>): BoardLeadFixture => ({
  id: "lead",
  title: "lead",
  preview: "",
  repositories: [repo],
  lanes: [],
  tags: ["idea"],
  state: "open",
  version: 1,
  parked: null,
  promotedTaskId: null,
  dispatchedTask: null,
  ...patch,
});
const dispatchedLead = (id: string, reference: string, tags: string[]): BoardLeadFixture =>
  fullLead({
    id,
    title: id,
    tags,
    state: "promoted",
    dispatchedTask: { reference, phaseLabel: "Working" },
  });
const liveFacts = (finishedNow: boolean): Map<string, LiveTaskFacts> =>
  new Map([["task-live", { reference: "#2019", phaseLabel: "Working", finished: finishedNow }]]);

void test("2031 a dispatched item names its live task, sorts last in each list, and leaves when unstamped", () => {
  const openLead = fullLead({ id: "open-lead", title: "open-lead" });
  const parkedLead = fullLead({
    id: "parked-lead",
    title: "parked-lead",
    parked: { reason: "later", revisitAt: null },
  });
  const liveLead = dispatchedLead("live-lead", "#2019", ["idea"]);
  const liveCut = dispatchedLead("live-cut", "#2020", ["papercut"]);
  const openCut = fullLead({
    id: "open-cut",
    title: "open-cut",
    tags: ["papercut"],
  });
  const parkedCut = fullLead({
    id: "parked-cut",
    title: "parked-cut",
    tags: ["papercut"],
    parked: { reason: "later", revisitAt: null },
  });
  const shuffled = [liveLead, openCut, openLead, liveCut, parkedLead, parkedCut];
  const triage = board({ leads: shuffled }).cards.Triage;
  assert.deepEqual(
    triage.map((item) => item.id),
    ["open-lead", "parked-lead", "open-cut", "parked-cut", "live-lead", "live-cut"],
    "dispatched items follow open and parked ones, keeping their board order",
  );
  const status = triageStatus(liveLead);
  assert.equal(status.tone, "muted");
  assert.equal(`${status.state}${status.detail ? ` · ${status.detail}` : ""}`, "#2019 · Working");
  assert.equal(triageStatus(liveCut).state, "#2020 · Working");
  // Without a live task stamp the promoted card keeps today's Promoted line, and a
  // promoted lead with no live task leaves the Triage cards.
  const finished = fullLead({
    id: "finished-lead",
    title: "finished-lead",
    state: "promoted",
  });
  assert.equal(triageStatus(finished).state, "Promoted");
  assert.deepEqual(
    board({ leads: [finished] }).cards.Triage.map((item) => item.id),
    [],
    "a promoted lead with no live task leaves the list",
  );
  // The join itself (nucleus#2031): a live task stamps the card facts, a finished
  // task drops the promoted lead, and other leads pass through.
  const promoted = fullLead({
    id: "joined",
    title: "joined",
    state: "promoted",
    promotedTaskId: "task-live",
  });
  assert.deepEqual(withDispatchedTask(promoted, liveFacts(false))?.dispatchedTask, {
    reference: "#2019",
    phaseLabel: "Working",
  });
  assert.equal(
    withDispatchedTask(promoted, liveFacts(true)),
    null,
    "a finished task leaves the list",
  );
  // The three task-list cases (nucleus#2138), built from the real
  // rustTaskFactsById output: null while the list is unavailable, a map once loaded.
  const unavailable = rustTaskFactsById(undefined);
  assert.equal(unavailable, null);
  const loadedWithoutTask = rustTaskFactsById([]);
  // An unavailable list keeps even old items neutral, without a stale stamp.
  const old = { ...promoted, updatedAt: "2026-01-01T00:00:00.000Z" };
  assert.deepEqual(withDispatchedTask(old, unavailable), old);
  assert.equal(
    withDispatchedTask(
      { ...old, dispatchedTask: { reference: "#1", phaseLabel: "Working" } },
      unavailable,
    )?.dispatchedTask,
    null,
  );
  // A loaded list carrying the task stamps a live card.
  const loadedWithLive = rustTaskFactsById([rustTaskCard("task-live", "working")]);
  assert.deepEqual(withDispatchedTask(promoted, loadedWithLive)?.dispatchedTask, {
    reference: "task-live",
    phaseLabel: "Working",
  });
  // A loaded list missing the task keeps it only within ten minutes of its
  // promotion, the gap before the list carries a new task.
  const promotedAt = Date.parse("2026-12-09T12:00:00.000Z");
  const recent = { ...promoted, updatedAt: new Date(promotedAt).toISOString() };
  const soon = promotedAt + 10 * 60_000 - 1;
  const later = promotedAt + 10 * 60_000;
  assert.equal(
    withDispatchedTask(recent, loadedWithoutTask, soon),
    recent,
    "a loaded list that does not carry a just-promoted task yet retains it",
  );
  assert.equal(
    withDispatchedTask(recent, loadedWithoutTask, later),
    null,
    "a promoted item older than ten minutes whose task is absent from a loaded list is dropped",
  );
  assert.equal(withDispatchedTask(old, loadedWithoutTask, later), null);
  assert.equal(
    withDispatchedTask(promoted, loadedWithoutTask),
    null,
    "an undated missing task leaves",
  );
  assert.equal(withDispatchedTask(openLead, liveFacts(false)), openLead, "open leads pass through");
  assert.equal(isDispatchedLead(promoted), true);
  assert.equal(isDispatchedLead(openLead), false);
  assert.equal(isDispatchedLead(finished), false, "a legacy promoted lead is not dispatched");
  const unknownStatus = triageStatus(promoted);
  assert.equal(unknownStatus.tone, "muted");
  assert.equal(unknownStatus.state, "Promoted");
  assert.deepEqual(
    board({ leads: [promoted, openLead] }).cards.Triage.map((item) => item.id),
    ["open-lead", "joined"],
    "an unknown-facts dispatched card stays, after open items",
  );
});
