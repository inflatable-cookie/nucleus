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
  isDispatchedLead,
  withDispatchedTask,
  UNOBSERVED_DISPATCH_MS,
  type LiveTaskFacts,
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
const lead = (id: string, lanes: string[]): Input["leads"][number] => ({
  id,
  title: id,
  preview: "Body",
  state: "open",
  lanes,
  repositories: [repo],
  tags: [],
  papercutArea: null,
  targets: [],
  check: null,
  approved: false,
  parked: null,
  recheck: null,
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
const all = (view: ReturnType<typeof board>) =>
  pipelineColumns.flatMap((name) => view.cards[name]).map((card) => card.id);

test("026 columns fold papercuts into Triage; Spec 032 puts Decisions ahead of Attention", () => {
  assert.deepEqual(
    [...pipelineColumns],
    ["Triage", "Decisions", "Attention", "Queued", "Working", "Review", "Closing"],
  );
});

test("026-13 every task phase lands in its mapped column", () => {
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
  assert.equal(
    pipelineColumn({ kind: "decision", id: "d", lanes: [], value: {} as never }),
    "Decisions",
  );
});

test("the board is one set of columns: each card once whatever its lane count, lanes kept on the card", () => {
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

test("026-14b a saved selection naming a removed project shows all, as the other views do", () => {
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
  assert.deepEqual(view.cards.Attention, [], "no task cards reach the Attention column");
  assert.equal(view.counts.Decisions, 2);
});

test("032 a decision carries the lanes of its linked leads and papercuts; an unlinked decision has none", () => {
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

test("032 General decisions stay visible under a project filter when linked leads belong elsewhere", () => {
  const other = { origin: "owner/project-d", path: "/project-d" };
  const otherProject = {
    key: "project-d",
    name: "Project-D",
    version: 1,

    repositories: [other],
    primary: other,
    drain: null,
  };
  const general = decision("general", { leads: ["project-d-lead"] });
  (general.askedBy as { project: unknown }).project = null;
  const rows = board({
    selection: ["app"],
    projects: [project, otherProject],
    linkedLeads: [{ id: "project-d-lead", lanes: [], repositories: [other] }],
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
    leads: [lead("live", ["first"])],
    decisions: [decision("d1", { leads: ["live"] }, { stale: true })] as Input["decisions"],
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
    leads: Array.from({ length: 300 }, (_, index) => lead(`bulk-${index}`, ["first"])),
  });
  assert.equal(view.counts.Triage, 300);
  assert.equal(view.cards.Triage.length, 300, "no five-card cell: the column scrolls instead");
});

// 026-12a (one shared card and one list scroll) and 026-13 (no Lanes or QA destination) are
// rendered by card-list-paging; their source scans are retired.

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

test("032 a linked promoted lead outside the card set places its decision through link facts alone", () => {
  const promoted = { id: "promoted-1", lanes: ["first"], repositories: [repo] };
  const view = board({
    leads: [lead("lead-1", ["second"])],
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

type BoardLeadFixture = Parameters<typeof triageStatus>[0];
const fullLead = (patch: Partial<BoardLeadFixture>): BoardLeadFixture => ({
  id: "lead",
  title: "lead",
  preview: "",
  repositories: [repo],
  lanes: [],
  tags: ["idea"],
  papercutArea: null,
  state: "open",
  version: 1,
  check: null,
  approved: false,
  targets: [],
  parked: null,
  recheck: null,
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
    papercutArea: "board",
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
  // fully promoted lead with no other repository to act on leaves the Triage cards.
  const finished = fullLead({
    id: "finished-lead",
    title: "finished-lead",
    state: "promoted",
    targets: [{ kind: "task", repository: repo.origin }],
  });
  assert.equal(triageStatus(finished).state, "Promoted");
  assert.deepEqual(
    board({ leads: [finished] }).cards.Triage.map((item) => item.id),
    [],
    "a promoted lead whose repositories all carry its task leaves the list",
  );
  // The join itself (nucleus#2031): a live task stamps the card facts, a finished
  // or missing task drops the promoted lead, and other leads pass through.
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
  // A task the board has not observed keeps the card unstamped only shortly after
  // its promotion; an older one (a pre-store task, or a failed list) leaves.
  const promotedAt = Date.parse("2026-12-09T12:00:00.000Z");
  const recent = { ...promoted, updatedAt: new Date(promotedAt).toISOString() };
  const soon = promotedAt + UNOBSERVED_DISPATCH_MS - 1;
  const later = promotedAt + UNOBSERVED_DISPATCH_MS;
  assert.equal(
    withDispatchedTask(recent, new Map(), soon),
    recent,
    "a loaded list that does not carry a just-promoted task yet retains it as unknown",
  );
  assert.equal(withDispatchedTask(recent, null, soon), recent, "unknown facts retain a new lead");
  assert.equal(withDispatchedTask(recent, new Map(), later), null, "an old missing task leaves");
  assert.equal(withDispatchedTask(recent, null, later), null, "old items leave on unknown facts");
  assert.equal(withDispatchedTask(promoted, new Map()), null, "an undated missing task leaves");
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
