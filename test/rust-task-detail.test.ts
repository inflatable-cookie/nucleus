/**
 * The Rust task view (Spec 071) mounted on the board's own Rust transport, once per
 * state in the approved mockup. Each fixture is the engine's serialized task detail,
 * next view and history, so the schema, the timeline reading and the actions are
 * exercised together. Each state asserts the attention panel, the timeline segments
 * and the available actions.
 */
import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { mount, required, installNativeStubs } from "./support/render";
import { waitFor } from "./support/fixtures";
import type { RustTaskDetail } from "../client/web/rust-board";

import {
  HOUR,
  MINUTE,
  card,
  engineTask,
  head,
  mergeCommit,
  now,
  prUrl,
  pushed,
  review,
  steps,
  work,
  type Fixture,
  type Step,
} from "./support/rust-task-detail-fixtures";

const opened: string[] = [];
const postReplies = new Map<string, { status: number; body: unknown }>();
const responses = new Map<string, unknown>();
const posts: Array<{ path: string; command: unknown }> = [];
// The board's module transport reads the global fetch when it loads.
globalThis.fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
  const path = String(input).replace(/^\/api\/engine/, "");
  if (init?.method === "POST") {
    posts.push({ path, command: JSON.parse(String(init.body)) });
    const reply = postReplies.get(path);
    if (reply) return Response.json(reply.body, { status: reply.status });
    return Response.json({ status: "pending", version: 7 }, { status: 202 });
  }
  const before = path.match(/[?&]before=(\d+)/)?.[1];
  const key = path.replace(/\?.*$/, "") + (before ? `?before=${before}` : "");
  if (!responses.has(key)) return Response.json({ error: "missing" }, { status: 404 });
  return Response.json(responses.get(key));
};

let dialog: Promise<typeof import("../client/task/rust-task")> | undefined;
const load = () => {
  if (!dialog) {
    installNativeStubs();
    dialog = import("../client/task/rust-task");
  }
  return dialog;
};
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

const mounted: Array<() => void> = [];
afterEach(() => {
  for (const unmount of mounted.splice(0)) unmount();
});

async function open(id: string, fixture: Fixture) {
  const { RustTaskDialog } = await load();
  const { detail, next, history } = engineTask(id, fixture);
  responses.set(`/tasks/${id}`, detail);
  responses.set(`/tasks/${id}/next`, next);
  responses.set(`/tasks/${id}/history`, history);
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const h = React.createElement;
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(RustTaskDialog, {
        id,
        summary: undefined,
        project: () => ({
          name: "Board Fixture",
          key: "board-fixture",
          badge: null,
        }),
        inline: true,
        c: colors,
        onClose: () => {},
        onOpenTask: (task: string) => opened.push(task),
        invalidate: () => {},
      }),
    }),
  );
  mounted.push(() => {
    ui.update(h(React.Fragment));
    client.clear();
  });
  await waitFor(
    () => Boolean(ui.query("Progress")) && !ui.text().includes("Loading task"),
    5000,
    `${id} loads`,
  );
  await waitFor(
    () =>
      Boolean(ui.query(/^Step /)) &&
      (fixture.commands.length === 0 ||
        Boolean(ui.query("Brief, collapsed") || ui.query("Brief, expanded"))),
    5000,
    `${id} settles`,
  );
  await new Promise((resolve) => setTimeout(resolve, 30));
  return { ui, client, detail };
}

const segments = (ui: ReturnType<typeof mount>) =>
  ui
    .all(/^(Queued|Working|Review|Merge|Close)( round \d+)? · /)
    .map((node) => node.props.accessibilityLabel as string);
/** Each segment's fill and tone, in order: "solid success", "wait warning", "track muted". */
const looks = (ui: ReturnType<typeof mount>) =>
  ui
    .all(/^(Queued|Working|Review|Merge|Close)( round \d+)? · /)
    .map((node) => String(node.props.testID).replace(/^segment /, ""));
const panel = (ui: ReturnType<typeof mount>) =>
  [
    "Planner question",
    "Your decision",
    "Needs attention",
    "Declined",
    "Held",
    "Report ready",
  ].filter((name) => ui.query(name));
const actions = (ui: ReturnType<typeof mount>) =>
  [
    "Promoted",
    "Hold",
    "Move, Move",
    "Done",
    "Cancel",
    "Recheck",
    "Release",
    "Amend",
    "Open answer",
  ].filter((name) => ui.query(name));

const done = (key: string, entered: number, left: number): Step => ({
  key,
  state: "done",
  visits: [{ enteredAtMs: entered, leftAtMs: left }],
});
const baseCommands = [
  { name: "cancel", preflight: "ready" },
  { name: "amend", preflight: "ready" },
  { name: "hold", preflight: "ready" },
  { name: "move", phase: "reviewing", preflight: "pending" },
  { name: "set_dependencies", preflight: "unavailable" },
  { name: "set_prerequisite_wait", preflight: "unavailable" },
];

void test("a failed detail refresh keeps the task visible and offers retry", async () => {
  const id = "detail-refresh";
  const { ui, client, detail } = await open(id, {
    phase: "working",
    stateLabel: "Working",
    attention: "active",
    steps: steps(
      done("queued", now - HOUR, now - MINUTE),
      { key: "working", state: "current" },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    commands: baseCommands,
  });
  assert.equal(ui.get("Hold").props.disabled, false);
  responses.delete(`/tasks/${id}`);
  await client.invalidateQueries({ queryKey: ["rust-board", "task", id, "detail"] });
  await waitFor(() => Boolean(ui.query("Retry")), 5000, "detail refresh failure is visible");
  assert.match(ui.text(), /Fixture task detail-refresh/);
  assert.match(ui.text(), /missing/);
  assert.equal(ui.get("Hold").props.disabled, true);
  responses.set(`/tasks/${id}`, detail);
  ui.press("Retry");
  await waitFor(
    () => !ui.query("Retry") && !ui.get("Hold").props.disabled,
    5000,
    "retry restores commands",
  );
});

void test("working: no panel, a live round, the worker's activity and routine actions", async () => {
  const { ui } = await open("working", {
    phase: "working",
    stateLabel: "Working",
    attention: "active",
    steps: steps(
      done("queued", now - 18 * HOUR, now - 51 * MINUTE),
      {
        key: "working",
        state: "current",
        activeSinceMs: now - 51 * MINUTE,
        visits: [{ enteredAtMs: now - 51 * MINUTE, leftAtMs: null }],
      },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    cards: [
      card("worker", 1, {
        startedAtMs: now - 51 * MINUTE,
        ended: false,
        activity: "Running engine tests",
      }),
    ],
    run: {
      role: "worker",
      thread: "worker-thread",
      instance: "task-fixture-run-worker-1",
      purpose: "Move lesson exports",
      reservedAt: now - 51 * MINUTE,
      lastSendAt: now - 51 * MINUTE,
      reviewHead: null,
      reported: false,
      revoked: false,
      activity: { label: "Running engine tests", startedAt: now - 2 * MINUTE },
    },
    commands: baseCommands,
  });
  assert.deepEqual(panel(ui), []);
  assert.deepEqual(segments(ui), [
    "Queued · complete",
    "Working round 1 · in progress",
    "Review · not started",
    "Merge · not started",
    "Close · not started",
  ]);
  assert.deepEqual(looks(ui), [
    "solid success",
    "solid accent",
    "track muted",
    "track muted",
    "track muted",
  ]);
  assert.equal(
    ui.query("Batch progress"),
    undefined,
    "non-batch task detail keeps its existing Progress card",
  );
  assert.match(ui.get(/^Step Queued:/).props.accessibilityLabel, /^Step Queued: done · 17h 9m$/);
  assert.match(
    ui.get(/^Step Working:/).props.accessibilityLabel,
    /^Step Working: current · 5[01]m \d+s$/,
  );
  assert.match(ui.text(), /Running engine tests/);
  assert.match(ui.text(), /fixture-worker-model/);
  assert.match(ui.text(), /51m \/ 3h/);
  assert.ok(ui.query("Open worker thread"), "the role links its thread");
  assert.doesNotMatch(
    ui.text(),
    /worker-thread|codex-fixture/,
    "no raw thread IDs or host internals",
  );
  assert.deepEqual(actions(ui), ["Hold", "Move, Move", "Cancel", "Amend"]);
  assert.match(ui.text(), /board-fixture#233/);
  assert.match(ui.text(), /Fixture task working/);
  assert.ok(ui.query("State: Working"), "status sits under the title");
});

void test("batch Progress card shows aggregate state and per-shard status with an opened PR link", async () => {
  const pr = "https://github.com/example/board-fixture/pull/234";
  const { ui, detail } = await open("batch", {
    phase: "working",
    stateLabel: "Working",
    attention: "active",
    steps: steps(
      done("queued", now - 3 * HOUR, now - 2 * HOUR),
      { key: "working", state: "current", activeSinceMs: now - 2 * HOUR },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    batch: {
      shardCount: 3,
      shardStates: {
        running: 1,
        waitingCapacity: 0,
        queued: 0,
        inReview: 1,
        done: 1,
        blockedOrError: 0,
      },
      totalItems: 12,
      doneItems: 6,
      failedItems: 2,
      reviewMode: "wave",
      pending: 1,
      leased: 1,
      done: 5,
      approved: 1,
      failed: 2,
      skipped: 2,
    },
    shards: [
      {
        shardIndex: 0,
        phase: "working",
        currentWave: 2,
        reviewedWave: 1,
        reviewedHead: null,
        head: null,
        pr: null,
        itemCounts: {
          pending: 1,
          leased: 1,
          done: 2,
          approved: 0,
          failed: 0,
          skipped: 0,
        },
        activeRole: "worker",
        waitReason: "running",
        question: null,
      },
      {
        shardIndex: 1,
        phase: "blocked",
        currentWave: 1,
        reviewedWave: 1,
        reviewedHead: "b".repeat(40),
        head: "b".repeat(40),
        pr: { url: pr, head: "b".repeat(40) },
        itemCounts: {
          pending: 0,
          leased: 0,
          done: 1,
          approved: 0,
          failed: 2,
          skipped: 1,
        },
        activeRole: null,
        waitReason: "question",
        question: {
          work: {
            prompt: "Retry these failures?",
            options: ["Retry", "Leave failed"],
          },
        },
      },
      {
        shardIndex: 2,
        phase: "done",
        currentWave: 2,
        reviewedWave: 2,
        reviewedHead: "c".repeat(40),
        head: "c".repeat(40),
        pr: null,
        itemCounts: {
          pending: 0,
          leased: 0,
          done: 2,
          approved: 1,
          failed: 0,
          skipped: 1,
        },
        activeRole: null,
        waitReason: null,
        question: null,
      },
    ],
    commands: baseCommands,
  });

  assert.deepEqual(detail.batch?.shardStates, {
    running: 1,
    waitingCapacity: 0,
    queued: 0,
    inReview: 1,
    done: 1,
    blockedOrError: 0,
  });
  assert.ok(ui.query("Batch progress"));
  assert.match(ui.text(), /3 shards · Wave review/);
  assert.match(ui.text(), /6\/12 items/);
  assert.ok(ui.query("Batch items: Done \/ approved 6, Skipped 2, Failed 2, Leased \/ pending 2"));
  assert.ok(ui.query("Shard status, 3 shards"));
  assert.ok(ui.query(/^Shard 0: Working, wave 2, reviewed wave 1, Worker active/));
  assert.ok(ui.query(/^Shard 1: Blocked, wave 1, reviewed wave 1, Open question/));
  assert.match(ui.text(), /Items · 1 done · 2 failed · 1 skipped/);
  assert.match(ui.text(), /Shard 2/);

  const { Linking } = await import("react-native");
  const opened = Reflect.get(Linking, "opened");
  assert.ok(Array.isArray(opened));
  const before = opened.length;
  ui.get("Open pull request for shard 1").props.onPress();
  assert.equal(opened[before], pr, "the shard PR action opens its URL");
});

void test("planner question: a warning panel with the Answer form collapsed, then answered", async () => {
  const question = {
    work: {
      prompt: "Delete the v1 importer now, or keep it behind a flag?",
      options: ["Delete it now", "Keep it behind the flag"],
    },
  };
  const { ui } = await open("question", {
    phase: "working",
    stateLabel: "Working · planner",
    attention: "attention",
    wait: "question",
    stateSinceMs: now - 14 * MINUTE,
    question,
    steps: steps(
      done("queued", now - 3 * HOUR, now - 2 * HOUR - 4 * MINUTE),
      {
        key: "working",
        state: "current",
        tone: "warning",
        elapsedMs: 110 * MINUTE,
      },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    cards: [
      card("worker", 1, {
        startedAtMs: now - 124 * MINUTE,
        endedAtMs: now - 14 * MINUTE,
        elapsedMs: 110 * MINUTE,
        outcome: { kind: "question", question },
      }),
    ],
    commands: [...baseCommands, { name: "answer", preflight: "ready" }],
    history: [
      {
        sequence: 4,
        content: { at: now - 14 * MINUTE },
        presentation: [{ kind: "question", question }],
      },
    ],
  });
  assert.deepEqual(panel(ui), ["Planner question"]);
  assert.match(ui.text(), /Delete the v1 importer now/);
  assert.deepEqual(segments(ui).slice(1, 2), ["Working round 1 · asked a question"]);
  assert.deepEqual(looks(ui).slice(1, 2), ["wait warning"]);
  assert.match(
    ui.get(/^Step Working:/).props.accessibilityLabel,
    /^Step Working: current · waiting 14m \d+s · 1h 50m$/,
  );
  assert.deepEqual(actions(ui), ["Hold", "Move, Move", "Cancel", "Amend", "Open answer"]);
  assert.equal(ui.query("Option, Option"), undefined, "the form starts collapsed");
  assert.ok(ui.query("Activity, collapsed"), "activity collapses while someone must act");

  ui.press("Open answer");
  ui.press("Option, Option");
  ui.press("Option: Keep it behind the flag");
  ui.press("Answer");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/question/commands"),
    5000,
    "answer posted",
  );
  assert.deepEqual(posts.find(({ path }) => path === "/tasks/question/commands")?.command, {
    answer: { work: "Keep it behind the flag" },
  });
});

void test("changes on round 2: Review stays lit amber, the PR card shows the latest findings", async () => {
  const { ui } = await open("changes", {
    phase: "working",
    stateLabel: "Changes",
    attention: "active",
    reviewRound: 2,
    steps: steps(
      done("queued", now - 9 * HOUR, now - 9 * HOUR + 7 * MINUTE),
      {
        key: "working",
        state: "current",
        activeSinceMs: now - 12 * MINUTE,
        visits: [
          { enteredAtMs: now - 9 * HOUR, leftAtMs: now - 6 * HOUR },
          { enteredAtMs: now - 12 * MINUTE, leftAtMs: null },
        ],
      },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    cards: [
      card("worker", 1, {
        startedAtMs: now - 9 * HOUR,
        endedAtMs: now - 7 * HOUR,
        elapsedMs: 132 * MINUTE,
        outcome: work(false),
      }),
      card("reviewer", 1, {
        startedAtMs: now - 7 * HOUR,
        endedAtMs: now - 6 * HOUR,
        elapsedMs: 41 * MINUTE,
        outcome: review("changes", "Stored export jobs have no migration.", [
          "No migration for stored export jobs",
        ]),
      }),
      card("worker", 2, {
        startedAtMs: now - 3 * HOUR,
        endedAtMs: now - 2 * HOUR,
        elapsedMs: 48 * MINUTE,
        outcome: work(true),
      }),
      card("reviewer", 2, {
        startedAtMs: now - HOUR,
        endedAtMs: now - 20 * MINUTE,
        elapsedMs: 37 * MINUTE,
        outcome: review("changes", "The retry path still writes the legacy header.", [
          "Retry path still writes the legacy header",
          "Envelope size guard measures characters, not bytes",
        ]),
      }),
      card("worker", 3, { startedAtMs: now - 12 * MINUTE, ended: false }),
    ],
    pullRequest: { url: prUrl, head: pushed },
    verdict: {
      reviewed: {
        head: pushed,
        decision: "changes",
        summary: "The retry path still writes the legacy header.",
      },
    },
    allowance: { usedMs: 182 * MINUTE, limitMs: 4 * HOUR, exhausted: false },
    commands: baseCommands,
  });
  assert.deepEqual(panel(ui), []);
  assert.deepEqual(segments(ui), [
    "Queued · complete",
    "Working round 1 · work submitted",
    "Working round 2 · revision pushed",
    "Working round 3 · in progress",
    "Review round 1 · changes requested",
    "Review round 2 · changes requested",
    "Merge · not started",
    "Close · not started",
  ]);
  assert.deepEqual(looks(ui), [
    "solid success",
    "solid success",
    "solid success",
    "solid accent",
    "solid warning",
    "solid warning",
    "track muted",
    "track muted",
  ]);
  assert.match(
    ui.get(/^Step Working:/).props.accessibilityLabel,
    /^Step Working: current · Round 3 · 1[12]m \d+s$/,
  );
  assert.equal(
    ui.get(/^Step Review:/).props.accessibilityLabel,
    "Step Review: done · Round 2 · 1h 18m",
  );
  assert.match(ui.text(), /PR #233/);
  assert.match(ui.text(), /Changes requested/);
  assert.match(ui.text(), /Envelope size guard measures characters, not bytes/);
  assert.ok(ui.query("Round 1 · changes requested"), "earlier rounds sit collapsed");
  assert.doesNotMatch(ui.text(), /No migration for stored export jobs/);
  assert.ok(ui.query("Open reviewer thread"));
  assert.deepEqual(actions(ui), ["Hold", "Move, Move", "Cancel", "Amend"]);
});

void test("merging with checks pending: a drifting merge step and the wait line, no panel", async () => {
  const { ui } = await open("merging", {
    // As the engine serves it: the checks wait carries no sentence of its own.
    phase: "merging",
    stateLabel: "Merging · checks",
    attention: "waiting",
    wait: "checks_pending",
    nextCheckAt: now + 4 * MINUTE,
    steps: steps(
      done("queued", now - HOUR, now - 58 * MINUTE),
      { key: "working", state: "done", elapsedMs: 46 * MINUTE },
      { key: "review", state: "done", elapsedMs: 21 * MINUTE },
      {
        key: "merge",
        state: "current",
        visits: [{ enteredAtMs: now - 8 * MINUTE, leftAtMs: null }],
      },
      { key: "close", state: "todo" },
    ),
    cards: [
      card("worker", 1, { elapsedMs: 46 * MINUTE, outcome: work(false) }),
      card("reviewer", 1, {
        elapsedMs: 21 * MINUTE,
        outcome: review("approve", "Pins the wire and updates both call sites."),
      }),
    ],
    pullRequest: { url: prUrl, head },
    verdict: {
      reviewed: {
        head,
        decision: "approve",
        summary: "Pins the wire and updates both call sites.",
      },
    },
    commands: baseCommands.filter(({ name }) => name !== "amend"),
  });
  assert.deepEqual(panel(ui), []);
  assert.deepEqual(segments(ui), [
    "Queued · complete",
    "Working round 1 · work submitted",
    "Review round 1 · approved",
    "Merge · in progress",
    "Close · not started",
  ]);
  assert.deepEqual(looks(ui), [
    "solid success",
    "solid success",
    "solid success",
    "wait accent",
    "track muted",
  ]);
  assert.match(
    ui.get(/^Step Merge:/).props.accessibilityLabel,
    /^Step Merge: current · [78]m \d+s$/,
  );
  assert.match(ui.text(), /Waiting for required checks/);
  assert.match(ui.text(), /Next check/);
  assert.match(ui.text(), /Approved/);
  assert.deepEqual(actions(ui), ["Hold", "Move, Move", "Cancel"]);
});

void test("done: the merged PR comes first, steps are complete and there is no footer", async () => {
  const finished = now - 2 * HOUR;
  const { ui } = await open("done", {
    phase: "done",
    stateLabel: "Done",
    attention: "finished",
    finishedAtMs: finished,
    stateSinceMs: finished,
    steps: steps(
      done("queued", now - 5 * HOUR, now - 5 * HOUR + 22 * MINUTE),
      { key: "working", state: "done", elapsedMs: 91 * MINUTE },
      { key: "review", state: "done", elapsedMs: 52 * MINUTE },
      done("merge", finished - 9 * MINUTE, finished - 6 * MINUTE),
      // A pre-1601 close: its entry time was never recorded.
      {
        key: "close",
        state: "done",
        visits: [{ enteredAtMs: null, leftAtMs: finished }],
      },
    ),
    cards: [
      card("worker", 1, { elapsedMs: 60 * MINUTE, outcome: work(false) }),
      card("reviewer", 1, {
        elapsedMs: 30 * MINUTE,
        outcome: review("changes", "", ["Settings migration leaves the old key readable"]),
      }),
      card("worker", 2, { elapsedMs: 31 * MINUTE, outcome: work(true) }),
      card("reviewer", 2, {
        elapsedMs: 22 * MINUTE,
        outcome: review("approve", "The command and its migrations are gone."),
      }),
    ],
    pullRequest: { url: prUrl, head },
    verdict: {
      reviewed: {
        head,
        decision: "approve",
        summary: "The command and its migrations are gone.",
      },
    },
    commands: [],
    history: [
      {
        sequence: 9,
        content: { at: finished },
        presentation: [{ kind: "finished", phase: "done" }],
      },
      {
        sequence: 8,
        content: { at: finished - 6 * MINUTE },
        presentation: [{ kind: "merged", commit: mergeCommit }],
      },
    ],
  });
  await waitFor(
    () => ui.text().includes(mergeCommit.slice(0, 7)),
    5000,
    "merge commit from history",
  );
  assert.deepEqual(panel(ui), []);
  assert.deepEqual(segments(ui), [
    "Queued · complete",
    "Working round 1 · work submitted",
    "Working round 2 · revision pushed",
    "Review round 1 · changes requested",
    "Review round 2 · approved",
    "Merge · complete",
    "Close · complete",
  ]);
  assert.deepEqual(looks(ui), [
    "solid success",
    "solid success",
    "solid success",
    "solid warning",
    "solid success",
    "solid success",
    "solid success",
  ]);
  assert.equal(
    ui.get(/^Step Close:/).props.accessibilityLabel,
    "Step Close: done",
    "an unrecorded time stays unknown",
  );
  assert.equal(
    ui.get(/^Step Review:/).props.accessibilityLabel,
    "Step Review: done · Round 2 · 52m",
  );
  assert.match(ui.text(), /Merged/);
  assert.match(ui.text(), /Approved · round 2/);
  assert.deepEqual(actions(ui), []);
  const order = ui.all(/^(Pull request|Progress)$/).map((node) => node.props.accessibilityLabel);
  assert.deepEqual(order, ["Pull request", "Progress"]);
});

const mergeSteps = () =>
  steps(
    done("queued", now - 5 * HOUR, now - 5 * HOUR + 3 * MINUTE),
    { key: "working", state: "done", elapsedMs: 160 * MINUTE },
    { key: "review", state: "done", elapsedMs: 29 * MINUTE },
    // The engine tones these merge waits as accent; the block reads from the wait and attention.
    {
      key: "merge",
      state: "current",
      visits: [{ enteredAtMs: now - 47 * MINUTE, leftAtMs: null }],
    },
    { key: "close", state: "todo" },
  );
const mergeCards = () => [
  card("worker", 1, { elapsedMs: 160 * MINUTE, outcome: work(false) }),
  card("reviewer", 1, {
    elapsedMs: 29 * MINUTE,
    outcome: review("approve", "Drops the endpoint."),
  }),
];

void test("blocked with Recheck: a mechanical merge block leads with Recheck, which posts the version", async () => {
  const { ui } = await open("blocked", {
    // As the engine serves a forge refusal: `external_merge_blocked`, its sentence, and Recheck offered.
    phase: "merging",
    stateLabel: "Merging · source",
    attention: "attention",
    wait: "external_merge_blocked",
    waitDetail:
      "the external merge commit is no longer on the task’s base branch. Use Recheck after the repair.",
    steps: mergeSteps(),
    cards: mergeCards(),
    pullRequest: { url: prUrl, head },
    verdict: {
      reviewed: { head, decision: "approve", summary: "Drops the endpoint." },
    },
    commands: [...baseCommands, { name: "recheck", preflight: "ready" }],
  });
  assert.deepEqual(panel(ui), ["Needs attention"]);
  assert.match(ui.text(), /no longer on the task’s base branch\. Use Recheck after the repair\./);
  assert.deepEqual(segments(ui).slice(3, 4), ["Merge · blocked"]);
  assert.deepEqual(looks(ui).slice(3, 4), ["solid danger"]);
  assert.equal(
    ui.get("Merge · blocked").props.tabIndex,
    0,
    "round and step evidence is keyboard reachable",
  );
  assert.match(
    ui.get(/^Step Merge:/).props.accessibilityLabel,
    /^Step Merge: current · blocked · 4[78]m \d+s$/,
  );
  assert.deepEqual(actions(ui), ["Hold", "Move, Move", "Cancel", "Recheck", "Amend"]);
  assert.ok(ui.query("Open pull request"));
  ui.press("Recheck");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/blocked/commands"),
    5000,
    "recheck posted",
  );
  assert.deepEqual(posts.find(({ path }) => path === "/tasks/blocked/commands")?.command, {
    recheck: 7,
  });
});

void test("a repair question is a block with Answer and no Recheck, as the engine offers it", async () => {
  const { ui } = await open("repair", {
    // As the engine serves it: `wait: question`, a warning step, no sentence, and no Recheck.
    phase: "merging",
    stateLabel: "Merging · planner",
    attention: "attention",
    wait: "question",
    stateSinceMs: now - 12 * MINUTE,
    question: { repair: "merge_blocked" },
    steps: steps(
      done("queued", now - 5 * HOUR, now - 5 * HOUR + 3 * MINUTE),
      { key: "working", state: "done", elapsedMs: 160 * MINUTE },
      { key: "review", state: "done", elapsedMs: 29 * MINUTE },
      {
        key: "merge",
        state: "current",
        tone: "warning",
        visits: [{ enteredAtMs: now - HOUR, leftAtMs: null }],
      },
      { key: "close", state: "todo" },
    ),
    cards: mergeCards(),
    pullRequest: { url: prUrl, head },
    verdict: {
      reviewed: { head, decision: "approve", summary: "Drops the endpoint." },
    },
    commands: [...baseCommands, { name: "answer", preflight: "ready" }],
  });
  assert.deepEqual(panel(ui), ["Needs attention"]);
  assert.match(ui.text(), /GitHub is blocking the merge\./);
  assert.deepEqual(looks(ui).slice(3, 4), ["solid danger"]);
  assert.match(
    ui.get(/^Step Merge:/).props.accessibilityLabel,
    /^Step Merge: current · blocked · 1[23]m \d+s$/,
  );
  assert.deepEqual(actions(ui), ["Hold", "Move, Move", "Cancel", "Amend", "Open answer"]);
  ui.press("Open answer");
  ui.type("Guidance", "Rerun the e2e job, then merge.");
  ui.press("Answer");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/repair/commands"),
    5000,
    "answer posted",
  );
  assert.deepEqual(posts.find(({ path }) => path === "/tasks/repair/commands")?.command, {
    answer: { work: "Rerun the e2e job, then merge." },
  });
});

void test("a dirty review shows its paths and recovery without an answer action", async () => {
  const { ui } = await open("dirty-review", {
    phase: "reviewing",
    stateLabel: "Reviewing · planner",
    attention: "attention",
    wait: "question",
    question: {
      dirty_review: {
        paths: " M source.ts",
        recovery: "nucleus move fixture#1 reviewing",
      },
    },
    steps: steps(
      done("queued", now - HOUR, now - HOUR + MINUTE),
      { key: "working", state: "done", elapsedMs: MINUTE },
      {
        key: "review",
        state: "current",
        tone: "warning",
        visits: [{ enteredAtMs: now - MINUTE, leftAtMs: null }],
      },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    commands: [...baseCommands, { name: "answer", preflight: "ready" }],
  });
  assert.deepEqual(panel(ui), ["Needs attention"]);
  assert.match(ui.text(), /source\.ts/);
  assert.match(ui.text(), /nucleus move fixture#1 reviewing/);
  assert.deepEqual(looks(ui).slice(2, 3), ["solid danger"]);
  assert.ok(!ui.query("Open answer"));
});

void test("an unanswered merge offers one resend, and only when the engine offers an answer", async () => {
  for (const offered of [true, false]) {
    const id = offered ? "resend" : "resend-inbox";
    const { ui } = await open(id, {
      phase: "merging",
      stateLabel: "Merging · Tom",
      attention: "attention",
      wait: "question",
      question: { repair: "merge_unanswered" },
      steps: mergeSteps(),
      cards: mergeCards(),
      pullRequest: { url: prUrl, head },
      verdict: {
        reviewed: { head, decision: "approve", summary: "Drops the endpoint." },
      },
      commands: offered ? [...baseCommands, { name: "answer", preflight: "ready" }] : baseCommands,
    });
    assert.match(ui.text(), /GitHub never answered the merge\./);
    assert.ok(!ui.query("Open answer"), "there is no guidance to write");
    assert.equal(Boolean(ui.query("Send merge again")), offered);
    if (!offered) continue;
    ui.press("Send merge again");
    await waitFor(
      () => posts.some(({ path }) => path === "/tasks/resend/commands"),
      5000,
      "resend posted",
    );
    assert.deepEqual(posts.find(({ path }) => path === "/tasks/resend/commands")?.command, {
      answer: "retry",
    });
  }
});

void test("a contradicted merge receipt shows the conflict and offers one resend when offered", async () => {
  const { ui } = await open("receipt-contradicted", {
    phase: "merging",
    stateLabel: "Merging · Tom",
    attention: "attention",
    wait: "question",
    question: { repair: "merge_receipt_contradicted" },
    steps: mergeSteps(),
    cards: mergeCards(),
    pullRequest: { url: prUrl, head },
    verdict: {
      reviewed: { head, decision: "approve", summary: "Drops the endpoint." },
    },
    commands: [...baseCommands, { name: "answer", preflight: "ready" }],
  });
  assert.match(
    ui.text(),
    /GitHub returned a merge receipt, but the pull request still reads as open\./,
  );
  assert.ok(!ui.query("Open answer"), "there is no guidance to write");
  ui.press("Send merge again");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/receipt-contradicted/commands"),
    5000,
    "resend posted",
  );
  assert.deepEqual(
    posts.find(({ path }) => path === "/tasks/receipt-contradicted/commands")?.command,
    { answer: "retry" },
  );
});

void test("queued on a prerequisite: the prerequisites, Promoted, and Cancel asks first", async () => {
  const { ui } = await open("queued", {
    phase: "queued",
    stateLabel: "Queued · prerequisite",
    attention: "waiting",
    wait: "prerequisite",
    steps: steps(
      {
        key: "queued",
        state: "current",
        visits: [{ enteredAtMs: now - 26 * HOUR, leftAtMs: null }],
      },
      { key: "working", state: "todo" },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    dependencies: [
      {
        taskId: "t-pin",
        reference: "board-fixture#87",
        title: "Pin the publishing wire",
        phase: "merging",
        status: "pending",
      },
      {
        taskId: "t-cut",
        reference: "silo#41",
        title: "Cut the release",
        phase: "done",
        status: "satisfied",
      },
    ],
    commands: [
      { name: "cancel", preflight: "ready" },
      { name: "amend", preflight: "ready" },
      { name: "hold", preflight: "ready" },
      { name: "promote", preflight: "ready" },
      { name: "set_dependencies", preflight: "ready" },
      { name: "set_prerequisite_wait", preflight: "unavailable" },
    ],
  });
  assert.deepEqual(panel(ui), []);
  assert.deepEqual(segments(ui), [
    "Queued · in progress",
    "Working · not started",
    "Review · not started",
    "Merge · not started",
    "Close · not started",
  ]);
  assert.deepEqual(looks(ui), [
    "wait accent",
    "track muted",
    "track muted",
    "track muted",
    "track muted",
  ]);
  assert.match(ui.get(/^Step Queued:/).props.accessibilityLabel, /^Step Queued: current · 1d 2h$/);
  assert.match(ui.text(), /board-fixture#87.*Pin the publishing wire.*Merging/);
  assert.match(ui.text(), /silo#41.*Cut the release.*Done/);
  assert.ok(ui.query("Edit prerequisites"));
  ui.press("Open board-fixture#87");
  assert.deepEqual(opened, ["t-pin"], "a prerequisite reference opens that task");
  assert.deepEqual(actions(ui), ["Promoted", "Hold", "Cancel", "Amend"]);
  ui.press("Cancel");
  assert.match(ui.text(), /Cancel this task\?/);
  assert.equal(
    posts.filter(({ path }) => path === "/tasks/queued/commands").length,
    0,
    "Cancel asks first",
  );
  ui.press("Cancel task");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/queued/commands"),
    5000,
    "cancel posted",
  );
  assert.deepEqual(posts.find(({ path }) => path === "/tasks/queued/commands")?.command, "cancel");
});

void test("an audit with no PR finishes with Done and a reason", async () => {
  const { ui } = await open("audit", {
    phase: "working",
    stateLabel: "Working · planner",
    attention: "waiting",
    wait: null,
    steps: steps(
      { key: "queued", state: "done" },
      {
        key: "working",
        state: "current",
        visits: [{ enteredAtMs: now - HOUR, leftAtMs: null }],
      },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    commands: [
      { name: "done", preflight: "ready" },
      { name: "cancel", preflight: "ready" },
    ],
  });
  assert.deepEqual(actions(ui), ["Done", "Cancel"]);
  ui.press("Done");
  assert.equal(ui.get("Mark done").props.disabled, true, "Done needs a reason");
  ui.type("Reason", "Audit reported; nothing to merge");
  ui.press("Mark done");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/audit/commands"),
    5000,
    "done posted",
  );
  assert.deepEqual(posts.find(({ path }) => path === "/tasks/audit/commands")?.command, {
    done: { reason: "Audit reported; nothing to merge" },
  });
});

void test("Hold, Accept report and Return each keep their own reason", async () => {
  const { ui, detail } = await open("drafts", {
    phase: "report_ready",
    stateLabel: "Report ready",
    attention: "attention",
    wait: null,
    report: {
      lane: "audit",
      planningBase: head,
      failure: null,
      delivery: {
        artifact: { key: "audit", version: 2, digest: "d".repeat(64) },
        summary: "Findings",
      },
    },
    steps: steps(
      { key: "queued", state: "done" },
      { key: "working", state: "done" },
      { key: "report_ready", state: "current" },
    ),
    commands: [
      { name: "hold", preflight: "ready" },
      { name: "move_work", preflight: "ready" },
      { name: "done", preflight: "pending" },
    ],
  });
  ui.press("Complete");
  ui.type("Acceptance reason", "Report accepted");
  ui.press("Return to work");
  assert.equal(
    ui.get("Revision instruction").props.value,
    "",
    "Return does not inherit the acceptance",
  );
  ui.type("Revision instruction", "Cover the second module");
  ui.press("Hold");
  assert.equal(ui.get("Reason").props.value, "", "Hold does not inherit either");
  ui.type("Reason", "Waiting on a ruling");
  ui.press("Keep running");

  // A successful command clears its own draft and leaves the others.
  postReplies.set("/tasks/drafts/commands", { status: 200, body: detail });
  ui.press("Hold");
  assert.equal(ui.get("Reason").props.value, "Waiting on a ruling");
  ui.press("Hold task");
  await waitFor(() => !ui.query("Hold task"), 5000, "hold accepted");
  assert.deepEqual(posts.findLast(({ path }) => path === "/tasks/drafts/commands")?.command, {
    hold: "Waiting on a ruling",
  });
  ui.press("Hold");
  assert.equal(ui.get("Reason").props.value, "");
  ui.press("Keep running");
  ui.press("Complete");
  assert.equal(ui.get("Acceptance reason").props.value, "Report accepted");
  ui.press("Return to work");
  assert.equal(ui.get("Revision instruction").props.value, "Cover the second module");
});

const reportSteps = (current: "working" | "report_ready") =>
  steps(
    { key: "queued", state: "done" },
    { key: "working", state: current === "working" ? "current" : "done" },
    { key: "report_ready", state: current === "report_ready" ? "current" : "todo" },
  );

void test("a delivered report offers one acceptance and no ordinary Done", async () => {
  const artifact = { key: "audit", version: 4, digest: "e".repeat(64) };
  const { ui } = await open("report-accept", {
    phase: "report_ready",
    stateLabel: "Report ready",
    attention: "attention",
    wait: null,
    report: {
      lane: "audit",
      planningBase: head,
      failure: null,
      delivery: { artifact, summary: "Three findings" },
    },
    steps: reportSteps("report_ready"),
    // The engine's `done` for a report is its exact acceptance, projected as pending.
    commands: [
      ...baseCommands.filter(({ name }) => name !== "move"),
      { name: "move_work", preflight: "ready" },
      { name: "done", preflight: "pending" },
    ],
  });
  assert.deepEqual(panel(ui), ["Report ready"]);
  assert.deepEqual(actions(ui), ["Hold", "Cancel", "Amend"], "no footer Done for a report");
  assert.equal(ui.all("Complete").length, 1, "one acceptance");
  assert.ok(ui.query("Return to work"));
  ui.press("Complete");
  ui.type("Acceptance reason", "Findings match the lane");
  ui.press("Accept report");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/report-accept/commands"),
    5000,
    "acceptance posted",
  );
  assert.deepEqual(posts.find(({ path }) => path === "/tasks/report-accept/commands")?.command, {
    done: { version: 7, artifact, reason: "Findings match the lane" },
  });
});

void test("a blocked report returns to work without a delivered artifact", async () => {
  const { ui } = await open("report-return", {
    phase: "blocked",
    stateLabel: "Blocked",
    attention: "attention",
    wait: null,
    report: {
      lane: "audit",
      planningBase: head,
      failure: "The lane save was refused",
      delivery: null,
    },
    steps: reportSteps("working"),
    commands: [
      { name: "cancel", preflight: "ready" },
      { name: "move_work", preflight: "ready" },
    ],
  });
  assert.deepEqual(panel(ui), ["Needs attention"]);
  assert.ok(!ui.query("Complete"), "nothing to accept");
  assert.ok(!ui.query("Done"));
  ui.press("Return to work");
  ui.type("Revision instruction", "Save the slice again");
  ui.press("Send instruction");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/report-return/commands"),
    5000,
    "return posted",
  );
  assert.deepEqual(posts.find(({ path }) => path === "/tasks/report-return/commands")?.command, {
    move_work: { instruction: "Save the slice again" },
  });
});

void test("every history record kind renders, and an unknown one is skipped", async () => {
  const at = (minutes: number) => ({ at: now - minutes * MINUTE });
  const { ui } = await open("history", {
    phase: "done",
    stateLabel: "Done",
    attention: "finished",
    finishedAtMs: now,
    steps: steps(
      { key: "queued", state: "done" },
      { key: "working", state: "done" },
      { key: "review", state: "done" },
      { key: "merge", state: "done" },
      { key: "close", state: "done" },
    ),
    commands: [],
    history: [
      {
        sequence: 9,
        content: at(1),
        presentation: [
          { kind: "finished", phase: "done" },
          { kind: "future_board_record", instance: "x" },
        ],
      },
      {
        sequence: 10,
        content: at(2),
        presentation: [{ kind: "approval_carried_over", approvedHead: head, newHead: mergeCommit }],
      },
      {
        sequence: 8,
        content: at(2),
        presentation: [{ kind: "merged", commit: mergeCommit }],
      },
      {
        sequence: 7,
        content: at(3),
        presentation: [
          {
            kind: "verdict",
            verdict: {
              accepted: { head, acceptance: { reason: "Merged by hand" } },
            },
          },
        ],
      },
      {
        sequence: 6,
        content: at(4),
        presentation: [
          {
            kind: "run_reported",
            instance: "r1",
            sentAtMs: now - 4 * MINUTE,
            outcome: review("approve", "Fine", []),
          },
          {
            kind: "verdict",
            verdict: {
              reviewed: { head, decision: "approve", summary: "Fine" },
            },
          },
          { kind: "run_ended", instance: "r1" },
        ],
      },
      {
        sequence: 5,
        content: at(5),
        presentation: [
          {
            kind: "run_reported",
            instance: "w1",
            sentAtMs: now - 5 * MINUTE,
            outcome: { kind: "blocked", reason: "Tests failed" },
          },
          {
            kind: "run_reported",
            instance: "w1",
            sentAtMs: now - 5 * MINUTE,
            outcome: { kind: "report", summary: "Done" },
          },
          {
            kind: "run_reported",
            instance: "w1",
            sentAtMs: now - 5 * MINUTE,
            outcome: { kind: "base_failure", summary: "Codex fixture broken by #714 on main" },
          },
          {
            kind: "run_reported",
            instance: "w1",
            sentAtMs: now - 5 * MINUTE,
            outcome: { kind: "future_outcome" },
          },
        ],
      },
      {
        sequence: 4,
        content: at(6),
        presentation: [
          { kind: "pull_request", url: prUrl },
          { kind: "question", question: { retry: { role: "worker" } } },
        ],
      },
      {
        sequence: 3,
        content: at(7),
        presentation: [
          {
            kind: "run_routing",
            instance: "w1",
            providerInstance: "codex-fixture",
            provider: "codex",
            model: "fixture-worker-model",
          },
          {
            kind: "run_started",
            instance: "w1",
            role: "worker",
            purpose: "Fixture",
            reviewHead: null,
            model: "fixture-worker-model",
            round: 2,
          },
        ],
      },
      {
        sequence: 2,
        content: { ...at(8), kind: "closeout_quiet_blocked" },
        presentation: [],
      },
      {
        sequence: 1,
        content: { ...at(9), kind: "parent_delivery_superseded" },
        presentation: [],
      },
      {
        sequence: 0,
        content: { ...at(10), kind: "parent_delivery_blocked" },
        presentation: [],
      },
    ],
  });
  await waitFor(() => Boolean(ui.query("More activity")), 5000, "history renders");
  ui.press("More activity");
  for (const text of [
    "Done",
    "Merged",
    "External merge accepted",
    "Approval kept: rebase left the diff unchanged",
    "Approved",
    "Run could not finish",
    "Tests failed",
    "Report delivered",
    "Base check failed",
    "Codex fixture broken by #714 on main",
    "Pull request opened",
    "Question asked",
    "Worker started round 2",
    "Closeout needs the task threads to be idle",
    "Replaced an obsolete task turn",
    "Task turn needs attention",
  ])
    assert.match(ui.text(), new RegExp(text));
  assert.equal(
    ui.text().match(/Approved/g)?.length,
    1,
    "a review outcome and its verdict show once",
  );
  assert.doesNotMatch(ui.text(), /invalid response|future_|codex-fixture/);
  assert.match(ui.text(), /Base check failed\s+Codex fixture broken by #714 on main/);
});

const reviewSteps = (merge: Step["state"]) =>
  steps(
    done("queued", now - 3 * HOUR, now - 3 * HOUR + MINUTE),
    { key: "working", state: "done" },
    { key: "review", state: merge === "current" ? "done" : "current" },
    { key: "merge", state: merge === "current" ? "current" : "todo" },
    { key: "close", state: "todo" },
  );

void test("a new question resets the answer form, so an old draft never pairs with a new head", async () => {
  const accept = (sha: string) => ({ accept: { head: sha } });
  const fixture = (sha: string): Fixture => ({
    phase: "merging",
    stateLabel: "Merging · Tom",
    entry: "review_entry",
    answerForm: "accept HEAD REASON",
    attention: "attention",
    wait: "question",
    question: accept(sha),
    steps: reviewSteps("current"),
    pullRequest: { url: prUrl, head: sha },
    commands: [...baseCommands, { name: "answer", preflight: "ready" }],
  });
  const { ui, client } = await open("accept", fixture(head));
  assert.deepEqual(panel(ui), ["Your decision"], "a review entry's accept is the operator's");
  ui.type("Reason", "Merged by hand at the first head");
  const { detail, next } = engineTask("accept", fixture(pushed));
  responses.set("/tasks/accept", { ...detail, version: 8 });
  responses.set("/tasks/accept/next", { ...next, version: 8 });
  await client.invalidateQueries();
  await waitFor(() => ui.text().includes(pushed), 5000, "the new question arrives");
  assert.equal(ui.get("Reason").props.value, "", "the draft cleared with the old question");
  ui.type("Reason", "Merged by hand at the new head");
  ui.press("Answer");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/accept/commands"),
    5000,
    "answer posted",
  );
  assert.deepEqual(posts.find(({ path }) => path === "/tasks/accept/commands")?.command, {
    answer: {
      accept: { head: pushed, reason: "Merged by hand at the new head" },
    },
  });
});

void test("without a committed verdict the PR shows no approval, and a reported review is evidence only", async () => {
  const { ui } = await open("no-verdict", {
    // The engine cleared the verdict after GitHub refused the head, keeping the PR binding.
    phase: "merging",
    stateLabel: "Merging",
    attention: "active",
    steps: reviewSteps("current"),
    cards: [
      card("worker", 1, { elapsedMs: 30 * MINUTE, outcome: work(false) }),
      card("reviewer", 1, {
        elapsedMs: 10 * MINUTE,
        outcome: review("approve", "Looks right."),
      }),
    ],
    pullRequest: { url: prUrl, head },
    verdict: null,
    commands: baseCommands,
  });
  assert.doesNotMatch(ui.text(), /Approved/);
  assert.match(ui.text(), /Round 1 · approved/);
});

void test("a reported run stops ticking, and an unrecorded attempt keeps the total unknown", async () => {
  const { ui } = await open("reported", {
    phase: "reviewing",
    stateLabel: "Reviewing",
    attention: "active",
    steps: steps(
      done("queued", now - 3 * HOUR, now - 3 * HOUR + MINUTE),
      { key: "working", state: "done" },
      // The report recorded five minutes and cleared the engine's active-run time.
      { key: "review", state: "current", activeSinceMs: null },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    cards: [
      card("worker", 1, { elapsedMs: null, outcome: work(false) }),
      card("worker", 2, { elapsedMs: 20 * MINUTE, outcome: work(true) }),
      card("reviewer", 1, {
        startedAtMs: now - 9 * MINUTE,
        ended: false,
        elapsedMs: 5 * MINUTE,
        outcome: review("approve", "Fine."),
      }),
    ],
    commands: baseCommands,
  });
  assert.deepEqual(segments(ui).slice(3, 5), ["Review round 1 · approved", "Merge · not started"]);
  assert.equal(ui.get(/^Step Review:/).props.accessibilityLabel, "Step Review: current · 5m");
  assert.equal(
    ui.get(/^Step Working:/).props.accessibilityLabel,
    "Step Working: done · Round 2",
    "a round without a time keeps the total unknown",
  );
});

void test("a cancelled task stops its timeline, shows where it stopped and keeps no panel", async () => {
  const cancelled = now - HOUR;
  const { ui } = await open("cancelled", {
    phase: "cancelled",
    stateLabel: "Cancelled",
    attention: "finished",
    finishedAtMs: cancelled,
    hold: { reason: "Waiting on the vendor", by: "operator" },
    steps: steps(
      done("queued", now - 3 * HOUR, now - 3 * HOUR + MINUTE),
      { key: "working", state: "current", tone: "muted" },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    cards: [card("worker", 1, { elapsedMs: 40 * MINUTE, outcome: work(false) })],
    commands: [],
    history: [
      {
        sequence: 9,
        content: { at: cancelled },
        presentation: [{ kind: "finished", phase: "cancelled", previousPhase: "working" }],
      },
    ],
  });
  await waitFor(() => ui.text().includes("Cancelled from Working"), 5000, "cancellation evidence");
  assert.deepEqual(panel(ui), [], "a cancelled hold needs no one");
  assert.deepEqual(
    segments(ui).slice(1, 2),
    ["Working round 1 · work submitted"],
    "no new round after cancellation",
  );
  assert.match(ui.get(/^Step Working:/).props.accessibilityLabel, /stopped/);
  assert.deepEqual(actions(ui), []);
});

void test("a declined decision tells the planner to move or cancel, with no Answer", async () => {
  const { ui } = await open("declined", {
    phase: "merging",
    stateLabel: "Merging · declined",
    attention: "attention",
    wait: "operator_declined",
    question: { accept: { head } },
    steps: reviewSteps("current"),
    commands: baseCommands,
  });
  assert.deepEqual(panel(ui), ["Declined"]);
  assert.match(ui.text(), /Move or cancel the task/);
  assert.doesNotMatch(ui.text(), /Your decision/);
  assert.equal(ui.query("Answer"), undefined);
});

void test("a full history page with no milestones still offers the next page", async () => {
  const sparse = Array.from({ length: 30 }, (_, index) => ({
    sequence: 100 - index,
    content: { at: now - index * MINUTE },
    presentation: [{ kind: "run_ended", instance: `run-${index}` }],
  }));
  responses.set("/tasks/sparse/history?before=71", [
    {
      sequence: 70,
      content: { at: now - HOUR },
      presentation: [{ kind: "merged", commit: mergeCommit }],
    },
  ]);
  const { ui } = await open("sparse", {
    phase: "working",
    stateLabel: "Working",
    attention: "active",
    steps: steps(
      done("queued", now - HOUR, now - 50 * MINUTE),
      { key: "working", state: "current" },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    commands: baseCommands,
    history: sparse,
  });
  await waitFor(() => Boolean(ui.query("More activity")), 5000, "More is offered on a sparse page");
  ui.press("More activity");
  await waitFor(() => ui.text().includes("Merged"), 5000, "the next page loads");
});

void test("a prerequisite edit saves against the version it opened at and keeps the draft on conflict", async () => {
  const dependency = (n: number) => ({
    taskId: `t-${n}`,
    reference: `fixture#${n}`,
    title: `Fixture ${n}`,
    phase: "working",
    status: "pending",
  });
  const fixture = (dependencies: Fixture["dependencies"]): Fixture => ({
    phase: "queued",
    stateLabel: "Queued · prerequisite",
    attention: "waiting",
    wait: "prerequisite",
    steps: steps(
      {
        key: "queued",
        state: "current",
        visits: [{ enteredAtMs: now - HOUR, leftAtMs: null }],
      },
      { key: "working", state: "todo" },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    dependencies,
    commands: [
      { name: "cancel", preflight: "ready" },
      { name: "set_dependencies", preflight: "ready" },
    ],
  });
  const { ui, client } = await open("prereq", fixture([dependency(1)]));
  ui.press("Edit prerequisites");
  ui.type("Prerequisites", "fixture#1\nfixture#3");
  // Another session adds fixture#2, moving the task to version 8.
  const { detail, next } = engineTask("prereq", fixture([dependency(1), dependency(2)]));
  responses.set("/tasks/prereq", { ...detail, version: 8 });
  responses.set("/tasks/prereq/next", { ...next, version: 8 });
  await client.invalidateQueries();
  await waitFor(
    () => ui.text().includes("Changed since you opened this"),
    5000,
    "the editor notices the change",
  );
  postReplies.set("/tasks/prereq/commands", {
    status: 409,
    body: { error: "The task changed. Reopen to edit." },
  });
  ui.press("Save prerequisites");
  await waitFor(() => ui.text().includes("The task changed"), 5000, "the conflict is shown");
  assert.deepEqual(posts.find(({ path }) => path === "/tasks/prereq/commands")?.command, {
    set_dependencies: { version: 7, depends_on: ["fixture#1", "fixture#3"] },
  });
  assert.equal(
    ui.get("Prerequisites").props.value,
    "fixture#1\nfixture#3",
    "the draft survives the refusal",
  );
});

void test("a retried round with an unrecorded attempt keeps its total unknown and names the live attempt", async () => {
  const { ui, client } = await open("retry", {
    phase: "working",
    stateLabel: "Working",
    attention: "active",
    reviewRound: 1,
    steps: steps(
      done("queued", now - 3 * HOUR, now - 3 * HOUR + MINUTE),
      { key: "working", state: "current", activeSinceMs: now - 4 * MINUTE },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    cards: [
      card("worker", 1, { elapsedMs: 50 * MINUTE, outcome: work(false) }),
      card("reviewer", 1, {
        elapsedMs: 10 * MINUTE,
        outcome: review("changes", "Fix it."),
      }),
      card("worker", 2, {
        model: "first-attempt-model",
        startedAtMs: now - 30 * MINUTE,
        endedAtMs: now - 20 * MINUTE,
        elapsedMs: null,
        outcome: {
          kind: "provider_limit",
          group: null,
          reset_at_ms: null,
          cause: null,
        },
      }),
      card("worker", 2, {
        model: "second-attempt-model",
        startedAtMs: now - 4 * MINUTE,
        ended: false,
      }),
    ],
    commands: baseCommands,
  });
  assert.match(
    ui.get(/^Step Working:/).props.accessibilityLabel,
    /^Step Working: current · Round 2 · attempt [34]m \d+s$/,
  );
  const live = ui.get("Working round 2 · in progress");
  assert.match(live.props.accessibilityLabel, /in progress/);
  assert.equal(live.props.testID, "segment solid accent");
  // The tooltip names the live attempt's model and time, and no earlier attempt's end.
  const { rustTimeline } = await import("../client/task/rust-timeline");
  // The lifecycle as the board's transport parsed it.
  const parsed = client.getQueryData<RustTaskDetail>(["rust-board", "task", "retry", "detail"]);
  assert.ok(parsed, "the board read the detail");
  const lifecycle = parsed.lifecycle;
  const working = rustTimeline(lifecycle, {
    phase: "working",
    attention: "active",
    wait: null,
    question: null,
    held: false,
    stateSinceMs: null,
    now: Date.now(),
  })[1];
  const tip = required(working, "the working timeline segment").segments.find(
    (segment) => segment.label === "Working round 2 · in progress",
  )!.hint;
  assert.match(tip, /second-attempt-model · round time not recorded, this attempt [34]m \d+s/);
  assert.doesNotMatch(tip, /first-attempt-model|→/);
});

void test("a cancelled, unreported attempt with no time stays unknown rather than 0m", async () => {
  const { ui } = await open("cancel-unknown", {
    phase: "cancelled",
    stateLabel: "Cancelled",
    attention: "finished",
    finishedAtMs: now - HOUR,
    steps: steps(
      done("queued", now - 3 * HOUR, now - 3 * HOUR + MINUTE),
      { key: "working", state: "current", tone: "muted" },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    cards: [
      card("worker", 1, {
        startedAtMs: now - 2 * HOUR,
        ended: false,
        elapsedMs: null,
      }),
    ],
    commands: [],
  });
  assert.deepEqual(segments(ui).slice(1, 2), ["Working round 1 · stopped"]);
  assert.equal(
    ui.get(/^Step Working:/).props.accessibilityLabel,
    "Step Working: current · stopped",
  );
  assert.doesNotMatch(ui.text(), /\b0m\b/);
});

void test("an open prerequisite draft survives a refresh that empties the list, and the conflict that follows", async () => {
  const dependency = {
    taskId: "t-1",
    reference: "fixture#1",
    title: "Fixture 1",
    phase: "working",
    status: "pending",
  };
  const fixture = (dependencies: Fixture["dependencies"]): Fixture => ({
    phase: "queued",
    stateLabel: "Queued · prerequisite",
    attention: "waiting",
    wait: "prerequisite",
    steps: steps(
      {
        key: "queued",
        state: "current",
        visits: [{ enteredAtMs: now - HOUR, leftAtMs: null }],
      },
      { key: "working", state: "todo" },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    dependencies,
    commands: [
      { name: "cancel", preflight: "ready" },
      { name: "set_dependencies", preflight: "ready" },
    ],
  });
  const { ui, client } = await open("prereq-empty", fixture([dependency]));
  ui.press("Edit prerequisites");
  ui.type("Prerequisites", "fixture#1\nfixture#3");
  // Another editor clears the last prerequisite; the task stays queued at version 8.
  const { detail, next } = engineTask("prereq-empty", {
    ...fixture([]),
    stateLabel: "Queued",
    wait: null,
  });
  responses.set("/tasks/prereq-empty", { ...detail, version: 8 });
  responses.set("/tasks/prereq-empty/next", { ...next, version: 8 });
  await client.invalidateQueries();
  await waitFor(
    () => ui.text().includes("Changed since you opened this"),
    5000,
    "the refresh arrives",
  );
  assert.equal(
    ui.get("Prerequisites").props.value,
    "fixture#1\nfixture#3",
    "the refresh keeps the open draft",
  );
  postReplies.set("/tasks/prereq-empty/commands", {
    status: 409,
    body: { error: "The task changed. Reopen to edit." },
  });
  ui.press("Save prerequisites");
  await waitFor(() => ui.text().includes("The task changed"), 5000, "the conflict is shown");
  assert.deepEqual(posts.find(({ path }) => path === "/tasks/prereq-empty/commands")?.command, {
    set_dependencies: { version: 7, depends_on: ["fixture#1", "fixture#3"] },
  });
  assert.equal(
    ui.get("Prerequisites").props.value,
    "fixture#1\nfixture#3",
    "the draft survives the refusal",
  );
  ui.press("Close prerequisites");
  assert.equal(ui.query("Prerequisites"), undefined, "closing the draft leaves no empty editor");
});

void test("batch shard review rounds stay separate by the label the engine sends", async () => {
  const { ui } = await open("batch-rounds", {
    phase: "reviewing",
    stateLabel: "Reviewing",
    attention: "active",
    steps: steps(
      done("queued", now - 3 * HOUR, now - 2 * HOUR),
      { key: "working", state: "done", elapsedMs: HOUR },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    cards: [
      card("reviewer", 1, {
        batchLabel: "Shard 0 · Wave 1",
        outcome: review("approve", "Shard zero is clean."),
      }),
      card("reviewer", 1, {
        batchLabel: "Shard 1 · Wave 1",
        outcome: review("changes", "Shard one needs work."),
      }),
    ],
    commands: baseCommands,
  });
  assert.deepEqual(
    segments(ui).filter((label) => label.startsWith("Review round 1")),
    [
      "Review round 1 · Shard 0 · Wave 1 · approved",
      "Review round 1 · Shard 1 · Wave 1 · changes requested",
    ],
  );
});

void test("parallel shard rounds run live from their own cards while the parent does not", async () => {
  const { ui } = await open("batch-rounds-live", {
    phase: "reviewing",
    stateLabel: "Reviewing",
    attention: "active",
    steps: steps(
      done("queued", now - 3 * HOUR, now - 2 * HOUR),
      { key: "working", state: "done", elapsedMs: HOUR },
      // No parent active run: the shard cards carry their own liveness.
      { key: "review", state: "current" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    cards: [
      card("reviewer", 1, {
        batchLabel: "Shard 0 · Wave 1",
        // The engine sends `active` only while the shard run is bound,
        // unrevoked and unreported.
        active: true,
        startedAtMs: now - 10 * MINUTE,
        ended: false,
        outcome: null,
      }),
      card("reviewer", 1, {
        batchLabel: "Shard 1 · Wave 1",
        startedAtMs: now - HOUR,
        endedAtMs: now - 50 * MINUTE,
        elapsedMs: 10 * MINUTE,
        outcome: review("approve", "Shard one is clean."),
      }),
    ],
    commands: baseCommands,
  });
  assert.deepEqual(
    segments(ui).filter((label) => label.startsWith("Review round 1")),
    [
      "Review round 1 · Shard 0 · Wave 1 · in progress",
      "Review round 1 · Shard 1 · Wave 1 · approved",
    ],
  );
  assert.doesNotMatch(ui.text(), /not reported/);
  const reviewSegments = segments(ui)
    .map((label, index) => ({ label, look: looks(ui)[index] }))
    .filter(({ label }) => label.startsWith("Review round 1"));
  assert.deepEqual(
    reviewSegments.map(({ look }) => look),
    ["solid accent", "solid success"],
  );
});

void test("a revoked shard round is not reported, not running, even started and unended", async () => {
  const { ui } = await open("batch-rounds-revoked", {
    phase: "reviewing",
    stateLabel: "Reviewing",
    attention: "attention",
    wait: "preparing_stalled",
    steps: steps(
      done("queued", now - 3 * HOUR, now - 2 * HOUR),
      { key: "working", state: "done", elapsedMs: HOUR },
      { key: "review", state: "current", tone: "warning" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    cards: [
      card("reviewer", 1, {
        batchLabel: "Shard 0 · Wave 1",
        // Revoked while preparing: the run stays bound and the card unended,
        // but the engine sends no `active` fact for it.
        startedAtMs: now - 10 * MINUTE,
        ended: false,
        outcome: null,
      }),
      card("reviewer", 1, {
        batchLabel: "Shard 1 · Wave 1",
        startedAtMs: now - HOUR,
        endedAtMs: now - 50 * MINUTE,
        elapsedMs: 10 * MINUTE,
        outcome: review("approve", "Shard one is clean."),
      }),
    ],
    commands: baseCommands,
  });
  assert.deepEqual(
    segments(ui).filter((label) => label.startsWith("Review round 1")),
    [
      "Review round 1 · Shard 0 · Wave 1 · not reported",
      "Review round 1 · Shard 1 · Wave 1 · approved",
    ],
  );
  const reviewLooks = segments(ui)
    .map((label, index) => ({ label, look: looks(ui)[index] }))
    .filter(({ label }) => label.startsWith("Review round 1"))
    .map(({ look }) => look);
  assert.deepEqual(reviewLooks, ["solid muted", "solid success"]);
});

void test("the answerer comes from the entry kind, not from the state label", async () => {
  for (const [id, entry, expected] of [
    ["accept-brief", "brief", ["Planner question"]],
    ["accept-review", "review_entry", ["Your decision"]],
  ] as const) {
    const { ui } = await open(id, {
      phase: "merging",
      // No actor suffix in the label: only the typed entry kind can decide.
      stateLabel: "Merging",
      entry,
      answerForm: "accept HEAD REASON",
      attention: "attention",
      wait: "question",
      question: { accept: { head } },
      steps: reviewSteps("current"),
      pullRequest: { url: prUrl, head },
      commands: [...baseCommands, { name: "answer", preflight: "ready" }],
    });
    assert.deepEqual(panel(ui), expected, `${entry} accept`);
    assert.equal(
      Boolean(ui.query("Reason")),
      entry === "review_entry",
      "only the operator's form starts open",
    );
  }
});

void test("batch exceptions answer as work or as an accept, by the typed form", async () => {
  const base: Fixture = {
    phase: "working",
    stateLabel: "Working",
    answerForm: "accept HEAD REASON | work TEXT",
    attention: "attention",
    wait: "question",
    question: {
      batch_exceptions: { head, prompt: "Two shards need a decision." },
    },
    steps: steps(
      done("queued", now - HOUR, now - 50 * MINUTE),
      { key: "working", state: "current", tone: "warning", elapsedMs: 10 * MINUTE },
      { key: "review", state: "todo" },
      { key: "merge", state: "todo" },
      { key: "close", state: "todo" },
    ),
    commands: [...baseCommands, { name: "answer", preflight: "ready" }],
  };
  const workRun = await open("batch-exceptions-work", base);
  assert.match(workRun.ui.text(), /Two shards need a decision\./);
  workRun.ui.press("Open answer");
  workRun.ui.type("Guidance", "Retry the failed items");
  workRun.ui.press("Answer");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/batch-exceptions-work/commands"),
    5000,
    "batch exceptions work answer posted",
  );
  assert.deepEqual(
    posts.find(({ path }) => path === "/tasks/batch-exceptions-work/commands")?.command,
    { answer: { work: "Retry the failed items" } },
  );

  const acceptRun = await open("batch-exceptions-accept", base);
  acceptRun.ui.press("Open answer");
  acceptRun.ui.type("Reason", "Merged by hand");
  acceptRun.ui.press("Answer");
  await waitFor(
    () => posts.some(({ path }) => path === "/tasks/batch-exceptions-accept/commands"),
    5000,
    "batch exceptions accept answer posted",
  );
  assert.deepEqual(
    posts.find(({ path }) => path === "/tasks/batch-exceptions-accept/commands")?.command,
    { answer: { accept: { head, reason: "Merged by hand" } } },
  );
});

void test("the task list drops one unreadable row and keeps the rest", async () => {
  const { createRustBoardTransport } = await import("../client/web/rust-board");
  const fixture: Fixture = {
    phase: "working",
    stateLabel: "Working",
    attention: "active",
    steps: steps({ key: "working", state: "current" }),
    commands: baseCommands,
  };
  const good = engineTask("good-one", fixture).detail;
  const other = engineTask("good-two", fixture).detail;
  const bad = { ...good, identity: { ...good.identity, id: "bad-one" }, phase: "exploded" };
  const transport = createRustBoardTransport(async () => Response.json([good, bad, other]));
  const rows = await transport.list(new AbortController().signal);
  assert.deepEqual(
    rows.map((row) => row.identity.id),
    ["good-one", "good-two"],
  );
});
