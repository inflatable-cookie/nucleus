import { rustOrderRows } from "./support/rust-order-fixture";
import { boardDarkFull, waitForLabel } from "./support/fixtures";
import assert from "node:assert/strict";
import { randomBytes, webcrypto } from "node:crypto";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createServer, type ServerResponse } from "node:http";
import { join } from "node:path";
import { test } from "node:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import React from "react";
import { JSDOM } from "jsdom";
import { z } from "zod";
import { mount, required, installNativeStubs, type HostNode } from "./support/render";
import { PluginRpcProvider } from "./support/board-shell";
import { planningFixture } from "./support/planning-fixture";
import { rustSurfaceProps } from "./support/rust-surface";
import { HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS } from "./support/budgets";
import { rustTaskCard as task } from "./support/rust-task-card";
import { nightlyProviders } from "./support/pool-shapes";
import { profilesSnapshot, type storageView } from "../client/web/rust-api";
import {
  createRustBoardTransport,
  groupRustTasks,
  listenForRustChanges,
  rustCardAgeAt,
  rustProjectActivity,
  rustQuestionText,
  rustTaskListKey,
  rustWaitDetail,
  type RustCommand,
  type RustConnectionState,
  type RustTask,
} from "../client/web/rust-board";
import { projectDormantByActivity } from "../shared/project-activity";
import { projectSchema } from "../shared/schema/projects";
import { generatedProjectBadge, projectBadgeWebStyle } from "../shared/t3/project-badge";

void test("dirty review question names changed files and the recovery command", () => {
  const text = rustQuestionText({
    dirty_review: {
      paths: " M src/example.ts",
      recovery: "nucleus move fixture#1 reviewing",
    },
  });
  assert.match(text, /src\/example\.ts/);
  assert.match(text, /nucleus move fixture#1 reviewing/);
});

void test("Rust board settings retain imported profile fields across edits", () => {
  const profile = {
    name: "Fixture",
    selection: {
      id: "fixture",
      provider: "claude",
      model: "fixture-model",
      effort: "high",
      capability: "worker",
      weight: "fewer",
    },
    group: "fixture-group",
    enabled: false,
    providerInstanceId: "claude-fixture",
    modeId: "accept-edits",
    featureValues: { speed: "priority", legacy: { data: true } },
    notes: "Fixture notes",
    unrated: true,
  };
  const saved = { profiles: [profile], pausedGroups: ["fixture-group"] };
  const settings = profilesSnapshot.parse({
    effectiveGroups: {},
    revision: "fixture-revision",
    configured: true,
    value: saved,
  });
  assert.deepEqual(settings.value, saved);
});

const head = "a".repeat(40);

void test("task-card progress shows batch totals and failures while leaving ordinary cards unchanged", async () => {
  installNativeStubs();
  const { RustTaskProgress } = await import("../client/task/rust-progress");
  const colors = {
    ...boardDarkFull,
    accent: "#346cf1",
    statusSuccess: "#19bc7d",
  } as never;
  const batch: RustTask = {
    ...task("batch-progress", "working"),
    batch: {
      shardCount: 3,
      shardStates: {
        running: 1,
        waitingCapacity: 0,
        queued: 0,
        inReview: 1,
        done: 0,
        blockedOrError: 1,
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
  };
  const listTransport = createRustBoardTransport(async () => Response.json([batch]));
  const [listBatch] = await listTransport.list(new AbortController().signal);
  assert.ok(listBatch);
  assert.deepEqual(listBatch.batch, batch.batch, "the task-list parser keeps the batch projection");

  const h = React.createElement;
  const ui = mount(h(RustTaskProgress, { task: listBatch, c: colors }));
  assert.match(ui.text(), /3 shards · 6\/12 items/);
  assert.ok(ui.query("2 failed items"), "the card flags failed items");
  assert.ok(ui.query("Batch progress: 3 shards, 6 of 12 items done or approved, 2 failed"));

  const plainTransport = createRustBoardTransport(async () =>
    Response.json([task("ordinary-progress", "working")]),
  );
  const [plainTask] = await plainTransport.list(new AbortController().signal);
  assert.ok(plainTask);
  assert.equal(
    plainTask.batch,
    undefined,
    "the task-list parser leaves ordinary cards without a batch",
  );
  ui.update(h(RustTaskProgress, { task: plainTask, c: colors }));
  assert.doesNotMatch(ui.text(), /shards|items|failed/);
  assert.equal(
    ui.query(/Batch progress/),
    undefined,
    "ordinary card keeps the lifecycle strip alone",
  );
  ui.update(h(React.Fragment));
});

async function capturedTaskOrderRows(): Promise<RustTask[]> {
  const raw: unknown = rustOrderRows();
  const transport = createRustBoardTransport(async () => Response.json(raw));
  return transport.list(new AbortController().signal);
}

function capturedTask(rows: RustTask[], id: string): RustTask {
  const row = rows.find(({ identity }) => identity.id === `captured-${id}`);
  assert.ok(row, `missing captured ${id} /v1/tasks row`);
  return row;
}

function taskCopy(row: RustTask, id: string, number: number): RustTask {
  const reference = `example#${number}`;
  return {
    ...row,
    identity: { ...row.identity, id: `test-${id}`, reference },
    number,
    reference,
  };
}

function stepEntered(row: RustTask, key: string, at: number): RustTask {
  return {
    ...row,
    lifecycle: {
      ...row.lifecycle,
      steps: row.lifecycle.steps.map((step) =>
        row.phase === "report_ready" && step.key === "review"
          ? { ...step, key: "report_ready", enteredAtMs: at }
          : step.key === key
            ? { ...step, enteredAtMs: at }
            : step,
      ),
    },
  };
}

void test("Rust task columns sort /v1/tasks scenarios by stable lifecycle times", async () => {
  // The scenarios extend an engine-generated row and use the board transport parser.
  const rows = await capturedTaskOrderRows();
  const needsBase = capturedTask(rows, "needs");
  const admittedAtMs = needsBase.lifecycle.admittedAtMs!;
  const needs = [
    {
      ...taskCopy(needsBase, "needs-new", 3),
      stateSinceMs: admittedAtMs + 1_000,
      latestEventAtMs: admittedAtMs + 99_000,
    },
    taskCopy(needsBase, "needs-old", 1),
    { ...taskCopy(needsBase, "needs-tie", 2), stateSinceMs: admittedAtMs },
  ];
  const queue = [
    taskCopy(capturedTask(rows, "queue"), "queue-normal", 2),
    taskCopy(capturedTask(rows, "heldQueue"), "queue-held", 1),
  ];
  const working = [
    stepEntered(
      taskCopy(capturedTask(rows, "working"), "working-new", 2),
      "working",
      admittedAtMs + 300,
    ),
    stepEntered(
      taskCopy(capturedTask(rows, "working"), "working-old", 1),
      "working",
      admittedAtMs + 100,
    ),
  ];
  const review = [
    stepEntered(
      taskCopy(capturedTask(rows, "review"), "review-new", 2),
      "review",
      admittedAtMs + 300,
    ),
    stepEntered(
      taskCopy(capturedTask(rows, "review"), "review-old", 1),
      "review",
      admittedAtMs + 100,
    ),
  ];
  const merging = [
    stepEntered(
      taskCopy(capturedTask(rows, "merging"), "merge-new", 2),
      "merge",
      admittedAtMs + 300,
    ),
    stepEntered(
      taskCopy(capturedTask(rows, "merging"), "merge-old", 1),
      "merge",
      admittedAtMs + 100,
    ),
  ];
  const closing = [
    stepEntered(
      taskCopy(capturedTask(rows, "closing"), "close-new", 2),
      "close",
      admittedAtMs + 300,
    ),
    stepEntered(
      taskCopy(capturedTask(rows, "closing"), "close-old", 1),
      "close",
      admittedAtMs + 100,
    ),
  ];
  const history = [
    {
      ...taskCopy(capturedTask(rows, "history"), "history-old", 1),
      lifecycle: {
        ...capturedTask(rows, "history").lifecycle,
        finishedAtMs: admittedAtMs + 100,
      },
    },
    {
      ...taskCopy(capturedTask(rows, "history"), "history-new", 2),
      lifecycle: {
        ...capturedTask(rows, "history").lifecycle,
        finishedAtMs: admittedAtMs + 300,
      },
    },
  ];

  assert.equal(required(needs[1], "the tie needs task").stateSinceMs, null);
  assert.deepEqual(
    groupRustTasks(needs).needs.map(({ identity }) => identity.id),
    ["test-needs-old", "test-needs-tie", "test-needs-new"],
  );
  assert.deepEqual(
    groupRustTasks(queue).queue.map(({ identity }) => identity.id),
    ["test-queue-normal", "test-queue-held"],
  );
  assert.deepEqual(
    groupRustTasks(working).working.map(({ identity }) => identity.id),
    ["test-working-old", "test-working-new"],
  );
  assert.deepEqual(
    groupRustTasks(review).review.map(({ identity }) => identity.id),
    ["test-review-old", "test-review-new"],
  );
  assert.deepEqual(
    groupRustTasks(merging).merging.map(({ identity }) => identity.id),
    ["test-merge-old", "test-merge-new"],
  );
  assert.deepEqual(
    groupRustTasks(closing).closing.map(({ identity }) => identity.id),
    ["test-close-old", "test-close-new"],
  );
  assert.deepEqual(
    groupRustTasks(history).history.map(({ identity }) => identity.id),
    ["test-history-new", "test-history-old"],
  );
  assert.equal(rustCardAgeAt(required(needs[1], "the tie needs task")), admittedAtMs);
  assert.equal(
    rustCardAgeAt({
      ...required(needs[0], "the oldest needs task"),
      latestEventAtMs: admittedAtMs + 199_000,
    }),
    admittedAtMs + 1_000,
  );
});

void test("Board queue column interleaves projects round-robin with active counts, priority and startability", async () => {
  const alphaRepo = "https://github.com/example/alpha";
  const alphaSibling = "https://github.com/example/alpha-web";
  const betaRepo = "https://github.com/example/beta";
  const gammaRepo = "https://github.com/example/gamma";
  const projects = [
    projectSchema.parse({
      key: "alpha",
      name: "Alpha",
      repositories: [
        { origin: "example/alpha", path: "/alpha" },
        { origin: "example/alpha-web", path: "/alpha-web" },
      ],
      primary: { origin: "example/alpha", path: "/alpha" },
    }),
    projectSchema.parse({
      key: "beta",
      name: "Beta",
      repositories: [{ origin: "example/beta", path: "/beta" }],
      primary: { origin: "example/beta", path: "/beta" },
    }),
    projectSchema.parse({
      key: "gamma",
      name: "Gamma",
      repositories: [{ origin: "example/gamma", path: "/gamma" }],
      primary: { origin: "example/gamma", path: "/gamma" },
    }),
  ];

  const makeTask = (
    id: string,
    phase: RustTask["phase"],
    repo: string,
    admittedAtMs: number,
    options: Partial<RustTask> = {},
  ): RustTask => ({
    ...task(id, phase, id, repo),
    lifecycle: { ...task(id, phase, id, repo).lifecycle, admittedAtMs },
    ...options,
  });

  const rows: RustTask[] = [
    // Active tasks: Alpha has 2 (1 working on primary repo, 1 reviewing on sibling repo); Gamma has 1 merging; Beta has 0.
    makeTask("alpha-active-1", "working", alphaRepo, 10),
    makeTask("alpha-active-2", "reviewing", alphaSibling, 11),
    makeTask("gamma-active-1", "merging", gammaRepo, 12),

    // Promoted startable tasks across Alpha (active=2), Beta (active=0), Gamma (active=1).
    makeTask("alpha-prom-1", "queued", alphaRepo, 100, {
      queuePriority: "promoted",
    }),
    makeTask("beta-prom-1", "queued", betaRepo, 200, {
      queuePriority: "promoted",
    }),
    makeTask("gamma-prom-1", "queued", gammaRepo, 150, {
      queuePriority: "promoted",
    }),

    // Normal startable batch: Alpha admitted earlier, Beta and Gamma admitted later.
    makeTask("alpha-n1", "queued", alphaRepo, 300),
    makeTask("alpha-n2", "queued", alphaSibling, 310),
    makeTask("beta-n1", "queued", betaRepo, 400),
    makeTask("beta-n2", "queued", betaRepo, 410),
    makeTask("gamma-n1", "queued", gammaRepo, 450),
    makeTask("gamma-n2", "queued", gammaRepo, 460),

    // Blocked / held queued tasks always sort after startable ones, even when promoted.
    makeTask("beta-held-prom", "queued", betaRepo, 50, {
      queuePriority: "promoted",
      hold: { reason: "Held" },
      wait: "hold",
    }),
    makeTask("alpha-prereq", "queued", alphaRepo, 60, { wait: "prerequisite" }),
    makeTask("beta-prereq", "queued", betaRepo, 70, { wait: "prerequisite" }),
  ];

  assert.deepEqual(
    groupRustTasks(rows, projects).queue.map(({ identity }) => identity.id),
    [
      // Startable + promoted: fewer active first (Beta=0, Gamma=1, Alpha=2)
      "beta-prom-1",
      "gamma-prom-1",
      "alpha-prom-1",
      // Startable + normal: round-robin per rank across projects ordered by active count (Beta=0, Gamma=1, Alpha=2)
      "beta-n1",
      "gamma-n1",
      "alpha-n1",
      "beta-n2",
      "gamma-n2",
      "alpha-n2",
      // Blocked/held: promoted before normal, fewer active first
      "beta-held-prom",
      "beta-prereq",
      "alpha-prereq",
    ],
  );

  // Unequal active counts (0 vs 1) with two queued tasks each interleave A1, B1, A2, B2 rather than blocking A1, A2, B1, B2.
  const unequalTwoEach: RustTask[] = [
    makeTask("b-active", "working", betaRepo, 10),
    makeTask("a1", "queued", alphaRepo, 200),
    makeTask("a2", "queued", alphaRepo, 210),
    makeTask("b1", "queued", betaRepo, 100),
    makeTask("b2", "queued", betaRepo, 110),
  ];
  assert.deepEqual(
    groupRustTasks(unequalTwoEach, projects).queue.map(({ identity }) => identity.id),
    ["a1", "b1", "a2", "b2"],
  );

  // When two projects tie on active tasks (0 active each), round-robin interleaves rank 0, 1, 2...
  const tiedBatch: RustTask[] = [
    makeTask("a1", "queued", alphaRepo, 100),
    makeTask("a2", "queued", alphaRepo, 110),
    makeTask("a3", "queued", alphaRepo, 120),
    makeTask("b1", "queued", betaRepo, 200),
    makeTask("b2", "queued", betaRepo, 210),
    makeTask("c1", "queued", gammaRepo, 300),
  ];
  assert.deepEqual(
    groupRustTasks(tiedBatch, projects).queue.map(({ identity }) => identity.id),
    ["a1", "b1", "c1", "a2", "b2", "a3"],
  );

  // Per-project Queue tab preserves internal admission order even across sibling repositories.
  const alphaOnly = rows.filter(
    (row) => row.identity.repository === alphaRepo || row.identity.repository === alphaSibling,
  );
  assert.deepEqual(
    groupRustTasks(alphaOnly, [required(projects[0], "the alpha project")]).queue.map(
      ({ identity }) => identity.id,
    ),
    ["alpha-prom-1", "alpha-n1", "alpha-n2", "alpha-prereq"],
  );
});

void test("project activity counts distinct recent tasks and linked planning items", () => {
  const repo = { origin: "example/board-fixture", path: "/fixture" };
  const project = projectSchema.parse({
    key: "app",
    name: "App",
    repositories: [repo],
    primary: repo,
  });
  const now = Date.UTC(2026, 10, 24);
  const cutoff = now - 3 * 24 * 60 * 60 * 1000;
  const running = { ...task("one", "working"), latestEventAtMs: cutoff - 1 };
  const done = { ...task("two", "done"), latestEventAtMs: now - 1 };
  const lead = {
    project: "app",
    id: "lead",
    at: new Date(now).toISOString(),
    taskIds: [],
  };
  const active = (tasks: RustTask[], leads: Parameters<typeof rustProjectActivity>[2]) =>
    !projectDormantByActivity(rustProjectActivity([project], tasks, leads)[0], now);
  assert.equal(active([running], []), false);
  assert.equal(active([running, done], []), true);
  assert.equal(active([running], [lead]), true);
  assert.equal(active([running], [{ ...lead, taskIds: ["one"] }]), false);
  assert.equal(active([running, done], [{ ...lead, taskIds: ["one", "two"] }]), false);
  assert.equal(active([running, { ...done, latestEventAtMs: cutoff }], []), false);
});

void test("Rust task status names the check and only shows a time while it is scheduled", () => {
  const row = task("retained", "working");
  const checking = rustWaitDetail({
    ...row,
    wait: "host_unknown",
    waitDetail: "Checking whether the message reached the task thread.",
    nextCheckAt: Date.UTC(2026, 10, 24, 17, 45),
  });
  assert.match(
    checking ?? "",
    /^Checking whether the message reached the task thread\. Next check at .+\.$/,
  );
  const blocked = rustWaitDetail({ ...row, wait: "host_observation_blocked" });
  assert.equal(blocked, "Open the task thread to check.");
});

void test("Rust task detail keeps Answer available alongside unknown command names", async (t) => {
  const id = "fixture";
  const path = `/api/engine/tasks/${id}`;
  const question = {
    work: {
      prompt: "Which approach should the worker use?",
      options: ["Recommended:|Keep the current approach", "Try a new approach"],
    },
  };
  const current = {
    ...task(id, "working"),
    attention: "attention",
    wait: "question",
    question,
  };
  const commands = [
    { name: "move", phase: "working", preflight: "ready" },
    { name: "answer", preflight: "ready" },
    { name: "done", preflight: "ready" },
    { name: "recheck", preflight: "ready" },
    { name: "set_dependencies", preflight: "ready" },
  ];
  const unknownCommand = { name: "future_task_action", preflight: "ready" };
  const history = [
    {
      sequence: 3,
      content: { at: 1_700_000_000_000 },
      presentation: [
        { kind: "run_ended", instance: "finished" },
        { kind: "question", question },
      ],
    },
  ];
  const responses = new Map<string, unknown>([
    [
      path,
      {
        ...current,
        createdAtMs: 1_700_000_000_000,
        brief: { text: "Fixture brief", version: 1 },
        pullRequest: null,
        verdict: null,
        run: null,
      },
    ],
    [path + "/next", { ...current, commands: [unknownCommand, ...commands, unknownCommand] }],
    [path + "/history?limit=30", history],
  ]);
  const transport = createRustBoardTransport(async (url) => {
    assert.ok(typeof url === "string" && responses.has(url));
    return Response.json(responses.get(url));
  });
  const { signal } = new AbortController();
  assert.deepEqual((await transport.detail(id, signal)).question, question);
  assert.deepEqual(await transport.history(id, undefined, signal), history);
  const warn = t.mock.method(console, "warn", (..._args: unknown[]) => {});
  const next = await transport.next(id, signal);
  assert.deepEqual(next.question, question);
  assert.deepEqual(next.commands, commands);
  assert.deepEqual((await transport.next(id, signal)).commands, commands);
  assert.equal(warn.mock.callCount(), 1);
  assert.ok(warn.mock.calls[0]?.arguments.includes(unknownCommand.name));

  responses.set(path + "/next", {
    ...current,
    commands: [{ name: "answer", preflight: "invalid" }],
  });
  await assert.rejects(transport.next(id, signal), /invalid response/);
});

void test("Rust task detail schema accepts full transcripts, per-step times, and pre-1601 nulls", async () => {
  const fullId = "full-cycle";
  const legacyId = "pre-1601";
  const baseTask = task(fullId, "done");
  const fullDetail = {
    ...baseTask,
    lifecycle: {
      ...baseTask.lifecycle,
      finishedAtMs: 43_000,
      steps: [
        {
          ...baseTask.lifecycle.steps[0],
          state: "done",
          tone: "success",
          enteredAtMs: 1_000,
          leftAtMs: 2_000,
          visits: [{ enteredAtMs: 1_000, leftAtMs: 2_000 }],
        },
        {
          ...baseTask.lifecycle.steps[1],
          state: "done",
          tone: "success",
          enteredAtMs: 21_000,
          leftAtMs: 31_000,
          visits: [
            { enteredAtMs: 2_000, leftAtMs: 11_000 },
            { enteredAtMs: 21_000, leftAtMs: 31_000 },
          ],
        },
        {
          ...baseTask.lifecycle.steps[2],
          state: "done",
          tone: "success",
          enteredAtMs: 31_000,
          leftAtMs: 41_000,
          visits: [
            { enteredAtMs: 11_000, leftAtMs: 21_000 },
            { enteredAtMs: 31_000, leftAtMs: 41_000 },
          ],
        },
        {
          ...baseTask.lifecycle.steps[3],
          state: "done",
          tone: "success",
          enteredAtMs: 41_000,
          leftAtMs: 42_000,
          visits: [{ enteredAtMs: 41_000, leftAtMs: 42_000 }],
        },
        {
          ...baseTask.lifecycle.steps[4],
          state: "done",
          tone: "success",
          enteredAtMs: 42_000,
          leftAtMs: 43_000,
          visits: [{ enteredAtMs: 42_000, leftAtMs: 43_000 }],
        },
      ],
      transcript: {
        completedReviews: 2,
        merged: true,
        question: null,
        questionUrl: null,
        questionOwner: null,
        externalAcceptances: [],
        cards: [
          {
            instance: "task-full-cycle-run-1",
            role: "worker",
            round: 1,
            purpose: "Full cycle",
            threadUrl: "t3-thread://v1/thread-w1",
            provider: "claude",
            providerInstance: "claude-fixture",
            model: "claude-model-1",
            modelObserved: true,
            startedAtMs: 3_000,
            endedAtMs: 11_000,
            elapsedMs: 7_000,
            ended: true,
            outcome: {
              kind: "work",
              url: "https://github.com/example/repo/pull/1",
              summary: "Initial work",
              revision: false,
            },
            activity: null,
          },
          {
            instance: "task-full-cycle-run-2",
            role: "reviewer",
            round: 1,
            purpose: "Checking round 1",
            threadUrl: "t3-thread://v1/thread-r1",
            provider: "codex",
            providerInstance: "codex-fixture",
            model: "codex-model-1",
            modelObserved: true,
            startedAtMs: 12_000,
            endedAtMs: 21_000,
            elapsedMs: 8_000,
            ended: true,
            outcome: {
              kind: "review",
              decision: "changes",
              summary: "Fix edge case",
              finding_titles: ["Missing null guard"],
              change_url: "https://github.com/example/repo/pull/1/commits/" + head,
            },
            activity: null,
          },
          {
            instance: "task-full-cycle-run-3",
            role: "worker",
            round: 2,
            purpose: "Full cycle",
            threadUrl: "t3-thread://v1/thread-w1",
            provider: "claude",
            model: "claude-model-2",
            startedAtMs: 22_000,
            endedAtMs: 25_000,
            elapsedMs: null,
            ended: true,
            outcome: {
              kind: "provider_limit",
              group: "shared",
              reset_at_ms: 90_000,
              cause: "Usage limit",
            },
            activity: null,
          },
          {
            instance: "task-full-cycle-run-4",
            role: "worker",
            round: 2,
            purpose: "Full cycle",
            threadUrl: "t3-thread://v1/thread-w1",
            provider: "claude",
            model: "claude-model-2",
            startedAtMs: 26_000,
            endedAtMs: 29_000,
            elapsedMs: 2_000,
            ended: true,
            outcome: {
              kind: "question",
              question: {
                work: { prompt: "Which option?", options: ["A", "B"] },
              },
            },
            activity: null,
          },
        ],
      },
    },
    createdAtMs: 1_000,
    brief: { text: "Fixture brief", version: 1 },
    pullRequest: { url: "https://github.com/example/repo/pull/1", head },
    verdict: {
      reviewed: { head, decision: "approve", summary: "Looks solid" },
    },
    run: null,
  };
  const legacyDetail = {
    ...task(legacyId, "done"),
    lifecycle: {
      ...baseTask.lifecycle,
      finishedAtMs: 10_000,
      steps: baseTask.lifecycle.steps.map((step, index) => ({
        ...step,
        state: "done",
        tone: "success",
        enteredAtMs: index === 0 ? 1_000 : null,
        leftAtMs: index === 4 ? 10_000 : null,
        visits:
          index === 0
            ? [{ enteredAtMs: 1_000, leftAtMs: null }]
            : index === 4
              ? [{ enteredAtMs: null, leftAtMs: 10_000 }]
              : [],
      })),
      transcript: {
        completedReviews: 0,
        merged: true,
        question: null,
        questionUrl: null,
        questionOwner: null,
        externalAcceptances: [],
        cards: [],
      },
    },
    createdAtMs: 1_000,
    brief: { text: "Legacy brief", version: 1 },
    pullRequest: null,
    verdict: null,
    run: null,
  };
  const responses = new Map<string, unknown>([
    [`/api/engine/tasks/${fullId}`, fullDetail],
    [`/api/engine/tasks/${legacyId}`, legacyDetail],
  ]);
  const transport = createRustBoardTransport(async (url) =>
    Response.json(responses.get(String(url))),
  );
  const { signal } = new AbortController();
  const parsedFull = await transport.detail(fullId, signal);
  assert.equal(parsedFull.lifecycle.steps[1]?.enteredAtMs, 21_000);
  assert.equal(parsedFull.lifecycle.steps[1]?.leftAtMs, 31_000);
  assert.equal(parsedFull.lifecycle.steps[1]?.visits?.length, 2);
  assert.equal(parsedFull.lifecycle.transcript?.cards.length, 4);
  assert.equal(parsedFull.lifecycle.transcript?.cards[1]?.round, 1);
  assert.equal(parsedFull.lifecycle.transcript?.cards[2]?.outcome?.kind, "provider_limit");

  const parsedLegacy = await transport.detail(legacyId, signal);
  assert.equal(parsedLegacy.lifecycle.steps[0]?.enteredAtMs, 1_000);
  assert.equal(parsedLegacy.lifecycle.steps[0]?.leftAtMs, null);
  assert.equal(parsedLegacy.lifecycle.steps[1]?.enteredAtMs, null);
  assert.equal(parsedLegacy.lifecycle.steps[4]?.leftAtMs, 10_000);
});

void test("the Done column and task detail accept a report without a lane or PR", async () => {
  const row = { ...task("audit", "done"), pullRequest: null };
  const report = {
    lane: null,
    planningBase: null,
    failure: null,
    delivery: { summary: "The audit found no changes to make." },
  };
  const transport = createRustBoardTransport(async (url) =>
    Response.json(
      String(url).endsWith("/audit")
        ? {
            ...row,
            createdAtMs: 1_000,
            brief: { text: "Audit", version: 1 },
            verdict: null,
            run: null,
            report,
          }
        : [row],
    ),
  );
  const { signal } = new AbortController();
  assert.deepEqual((await transport.detail("audit", signal)).report, report);
  const groups = groupRustTasks(await transport.list(signal));
  assert.equal(groups.history[0]?.identity.id, "audit");
});

void test("Rust list rows keep older PR-omitted rows, no-PR rows, and retained PRs readable", async () => {
  const rows = [
    {
      ...task("merged", "done", "example#11"),
      title: "Merged task",
      lanes: ["delivery"],
      pullRequest: {
        url: "https://github.com/example/board-fixture/pull/11",
        head,
      },
      lifecycle: { ...task("merged", "done").lifecycle, finishedAtMs: 30_000 },
    },
    {
      ...task("report", "done", "example#10"),
      title: "Report task",
      lanes: ["delivery"],
      pullRequest: null,
      lifecycle: { ...task("report", "done").lifecycle, finishedAtMs: 20_000 },
    },
    {
      ...task("legacy", "done", "example#9"),
      title: "Legacy task",
      lanes: ["delivery"],
      lifecycle: { ...task("legacy", "done").lifecycle, finishedAtMs: 10_000 },
    },
    {
      ...task("custom-url", "cancelled", "example#8"),
      title: "Custom URL task",
      lanes: ["delivery"],
      pullRequest: { url: "https://example.invalid/custom/change", head },
      lifecycle: {
        ...task("custom-url", "cancelled").lifecycle,
        finishedAtMs: 5_000,
      },
    },
  ];
  const requested: string[] = [];
  const transport = createRustBoardTransport(async (url) => {
    requested.push(String(url));
    return Response.json(rows);
  });
  const parsed = await transport.list(new AbortController().signal);
  assert.deepEqual(requested, ["/api/engine/tasks"]);
  assert.equal(parsed[0]?.pullRequest?.url, "https://github.com/example/board-fixture/pull/11");
  assert.equal(parsed[1]?.pullRequest, null);
  assert.equal(parsed[2]?.pullRequest, undefined);
  assert.equal(parsed[3]?.pullRequest?.url, "https://example.invalid/custom/change");
});

async function eventually(
  check: () => boolean,
  message: string,
  timeout = HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
) {
  const deadline = Date.now() + timeout;
  while (!check() && Date.now() < deadline)
    await new Promise<void>((resolve) => setTimeout(resolve, 15));
  assert.ok(check(), message);
}

/** Settle the stream's pending microtasks without advancing a mocked clock. */
async function flushTurns() {
  for (let turn = 0; turn < 12; turn++) await Promise.resolve();
}

/** A board whose event stream never sends a chunk until the test drives it. */
function liveStreamProbe() {
  const controllers: ReadableStreamDefaultController<Uint8Array>[] = [];
  const cancels: number[] = [];
  const signals: (AbortSignal | null | undefined)[] = [];
  let fetches = 0;
  const fetcher: typeof fetch = (_input, init) => {
    const attempt = ++fetches;
    signals.push(init?.signal);
    return Promise.resolve(
      new Response(
        new ReadableStream<Uint8Array>({
          start: (controller) => controllers.push(controller),
          cancel: () => {
            cancels.push(attempt);
          },
        }),
      ),
    );
  };
  return { fetcher, controllers, cancels, signals, fetches: () => fetches };
}

/** The board callbacks a live stream drives, plus what the test can observe. */
function liveStreamBoard() {
  const states: string[] = [];
  const observed = { resyncs: 0 };
  const board = {
    resync: () => {
      observed.resyncs++;
    },
    settingsChanged: () => {},
    storageChanged: () => {},
    planningChanged: () => {},
    profileUsageChanged: () => {},
    connection: (state: RustConnectionState) => {
      states.push(state);
    },
  };
  return { board, states, observed };
}

void test("the paired Board tracks Rust task changes and uses the next command contract", async (t) => {
  const root = await mkdtemp(join(process.env.TMPDIR!, "rust-board-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const key = randomBytes(32).toString("hex");
  const running = {
    ...task("running", "working", "old display reference"),
    number: 81,
    reference: "board-fixture#81",
  };
  const blocked: RustTask = {
    ...task("blocked", "queued", "Blocked task"),
    question: { retry: { role: "worker" } } satisfies RustTask["question"],
    wait: "question",
    attention: "attention",
  };
  const rows = [
    running,
    blocked,
    task("reviewing", "reviewing"),
    task("merging", "merging"),
    {
      ...task("closing", "closing"),
      wait: "workspace_blocked",
      attention: "attention" as const,
    },
    {
      ...task("history-oldest", "done"),
      stateSinceMs: 1_790_000_000_000,
      latestEventAtMs: 1_799_000_000_000,
    },
    {
      ...task("history-middle", "cancelled"),
      stateSinceMs: 1_795_000_000_000,
      latestEventAtMs: 1_795_000_000_000,
    },
    ...Array.from({ length: 23 }, (_, i) => {
      const past = task(`past-${String(i).padStart(2, "0")}`, "done");
      return {
        ...past,
        lifecycle: { ...past.lifecycle, finishedAtMs: 1_794_000_000_000 + i },
      };
    }),
    { ...task("history-newest", "done"), stateSinceMs: 1_796_000_000_000 },
    ...Array.from({ length: 25 }, (_, index) => task(`queued-${index}`, "queued")),
  ];
  const posts: { path: string; command: unknown }[] = [];
  const calls: {
    path: string;
    authorization?: string;
    cookie?: string;
  }[] = [];
  const streams = new Set<ServerResponse>();
  let activity = "Editing the fixture";
  let moveReadiness: "pending" | "ready" = "pending";
  let authorityCold = false;
  let briefVersion = 3;
  let briefText = "Fixture brief";
  let loseAmendReply = false;
  const engine = createServer(async (req, res) => {
    const path = req.url ?? "";
    calls.push({
      path,
      authorization: req.headers.authorization,
      cookie: req.headers.cookie,
    });
    if (path === "/api/engine/pair" && req.headers.authorization === `Bearer ${key}`) {
      res
        .writeHead(204, {
          "set-cookie": "board_session=fixture; HttpOnly; SameSite=Strict",
        })
        .end();
      return;
    }
    if (req.headers.cookie !== "board_session=fixture") {
      res.writeHead(401).end();
      return;
    }
    const json = (value: unknown, status = 200) =>
      res.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(value));
    if (path === "/api/engine/session") {
      json({
        id: "fixture-session",
        canEditSettings: true,
      });
      return;
    }
    const snapshot = (value: unknown) => ({
      configured: true,
      revision: "1",
      value,
    });
    const settings: Record<string, unknown> = {
      profiles: {
        ...snapshot({ profiles: [], pausedGroups: [] }),
        effectiveGroups: {},
      },
      dispatch: snapshot({
        usage: "normal",
        usageUntilMs: null,
        heavySlots: 4,
        totalSlots: 4,
        projectDefaultSlots: 4,
        projectSlotOverrides: {},
        mode: "running",
      }),
      projects: { settings: snapshot({ projects: {} }), resolvedPlanners: {} },
      hosts: {
        settings: snapshot({ t3: null }),
        active: { endpoint: "", status: "reachable" },
      },
      storage: {
        settings: snapshot({
          enabled: true,
          workRoot: null,
          logRoot: null,
          scratchRoot: null,
          retention: { keepNewest: 5, maxAgeDays: null },
        }),
        active: {
          databaseRoot: "/fixture/db",
          workRoot: "/fixture/work",
          backupRoot: "/fixture/backups",
          scratchRoot: "/fixture/scratch",
          logRoot: "/fixture/logs",
        },
      },
    };
    const domain = path.match(/^\/api\/engine\/settings\/(\w+)$/)?.[1];
    if (domain && domain in settings) {
      json(settings[domain]);
      return;
    }
    if (path === "/api/engine/theme") {
      json({ theme: null });
      return;
    }
    if (path === "/api/engine/events") {
      streams.add(res);
      res.on("close", () => streams.delete(res));
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write("event: refresh\ndata: {}\n\n");
      return;
    }
    if (path === "/api/engine/tasks") {
      json(rows);
      return;
    }
    const [, , , , id, route] = path.split("/");
    const row = rows.find((row) => row.identity.id === id);
    if (!row) {
      json({ error: "missing" }, 404);
      return;
    }
    if (req.method === "POST" && route === "commands") {
      if (authorityCold) {
        json({ error: "planner authority is not yet known. Retry shortly." }, 503);
        return;
      }
      const parts: Uint8Array[] = [];
      for await (const part of req) parts.push(part);
      const command: unknown = JSON.parse(Buffer.concat(parts).toString());
      posts.push({ path, command });
      if (
        typeof command === "object" &&
        command !== null &&
        "amend" in command &&
        typeof command.amend === "string" &&
        "briefVersion" in command
      ) {
        if (command.briefVersion !== briefVersion) {
          json(
            {
              error: "The brief changed. Reopen Amend to edit the latest version.",
            },
            409,
          );
          return;
        }
        briefText = command.amend;
        briefVersion++;
        if (loseAmendReply) {
          loseAmendReply = false;
          res.destroy();
          return;
        }
      }
      if (
        typeof command === "object" &&
        command !== null &&
        "move" in command &&
        moveReadiness === "pending"
      ) {
        json({ status: "pending", version: row.version }, 202);
        return;
      }
      if (
        typeof command === "object" &&
        command !== null &&
        "answer" in command &&
        id === "blocked"
      ) {
        row.question = null;
        row.wait = null;
        row.attention = "waiting";
        row.version++;
      }
      if (
        typeof command === "object" &&
        command !== null &&
        "move" in command &&
        command.move === "reviewing"
      ) {
        row.phase = "reviewing";
        row.version++;
      }
      if (typeof command === "object" && command !== null && "promote" in command) {
        row.queuePriority = "promoted";
        row.version++;
      }
      if (typeof command === "object" && command !== null && "demote" in command) {
        row.queuePriority = "normal";
        row.version++;
      }
      json(row);
      return;
    }
    if (route === "next") {
      json({
        version: row.version,
        phase: row.phase,
        wait: row.wait,
        question: row.question,
        nextCheckAt: row.nextCheckAt,
        attention: row.attention,
        allowance: { usedMs: 180_000, limitMs: 3_600_000, exhausted: false },
        stateLabel: row.stateLabel,
        stateSinceMs: row.stateSinceMs,
        commands: [
          { name: "move", phase: "reviewing", preflight: moveReadiness },
          { name: "move", phase: "done", preflight: "unavailable" },
          ...(row.wait === "workspace_blocked" ? [{ name: "recheck", preflight: "ready" }] : []),
          { name: "cancel", preflight: "ready" },
          { name: "amend", preflight: "ready" },
          { name: "hold", preflight: "ready" },
          { name: "set_dependencies", preflight: "unavailable" },
          { name: "set_prerequisite_wait", preflight: "unavailable" },
          ...(row.question
            ? [
                { name: "future_board_action", preflight: "ready" },
                { name: "answer", preflight: "ready" },
              ]
            : []),
        ],
      });
      return;
    }
    if (route?.startsWith("history?")) {
      json([
        {
          sequence: 6,
          content: {
            at: 1_700_000_000_000,
            detail: "run ticket material is not a display record",
          },
          presentation: [
            {
              kind: "run_started",
              instance: "finished",
              role: "reviewer",
              purpose: "Checking round 1",
              reviewHead: head,
            },
            {
              kind: "pull_request",
              url: "https://github.com/example/board-fixture/pull/1",
            },
          ],
        },
        {
          // The engine's serialized presentation: routing, a review outcome,
          // and a record kind from a newer engine that the board must skip.
          sequence: 5,
          content: { at: 1_699_999_000_000 },
          presentation: [
            {
              kind: "run_routing",
              instance: "finished",
              providerInstance: "claude-fixture",
              provider: "claude",
              model: "fixture-model",
            },
            {
              kind: "run_reported",
              instance: "finished",
              sentAtMs: 1_699_999_000_000,
              outcome: {
                kind: "review",
                decision: "changes",
                summary: "Retry drops the lease.",
                finding_titles: ["Lease is never released"],
                change_url: null,
              },
            },
            { kind: "future_board_record", instance: "finished" },
          ],
        },
      ]);
      return;
    }
    json({
      ...row,
      createdAtMs: 1_700_000_000_000,
      brief: {
        text: briefText,
        version: briefVersion,
        digest: Array(32).fill(1),
      },
      sharedModel:
        id === "running"
          ? "Worker shares fixture-model with the reviewer: required worker profile"
          : undefined,
      pullRequest:
        id === "running" ? { url: "https://github.com/example/board-fixture/pull/1", head } : null,
      verdict: null,
      run:
        id === "running"
          ? {
              role: "worker",
              thread: "child-thread",
              instance: "current",
              purpose: "Implement the fixture",
              reservedAt: 1_700_000_000_000,
              lastSendAt: 1_700_000_000_000,
              revoked: false,
              activity: { label: activity, startedAt: 1_700_000_000_000 },
            }
          : null,
    });
  });
  await new Promise<void>((resolve) => engine.listen(0, "127.0.0.1", resolve));
  t.after(() => {
    engine.closeAllConnections();
    return new Promise<void>((resolve) => engine.close(() => resolve()));
  });
  const engineAddress = engine.address();
  assert.ok(engineAddress && typeof engineAddress !== "string");

  const { buildEngineBoard } = await (new Function(
    "return import('../scripts/build-web.mjs')",
  )() as Promise<{ buildEngineBoard(path: string): Promise<void> }>);
  await buildEngineBoard(root);
  const bundle = await readFile(join(root, "app.js"), "utf8");
  assert.ok(!bundle.includes(key));
  assert.doesNotMatch(bundle, /NUCLEUS_BOARD_ENGINE_(KEY|URL)|RustBoardProxy/);

  const origin = `http://127.0.0.1:${engineAddress.port}`;
  const link = `${origin}/#token=${key}`;
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: link,
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  let cookie = "";
  const fetcher: typeof fetch = async (input, options = {}) => {
    const path = String(input);
    const headers = new Headers(options.headers);
    if (cookie) headers.set("cookie", cookie);
    if (options.method === "POST") headers.set("origin", origin);
    const response = await fetch(origin + path, { ...options, headers });
    cookie = response.headers.get("set-cookie")?.split(";")[0] ?? cookie;
    return response;
  };
  const text = () => dom.window.document.body.textContent ?? "";
  const click = async (label: string) => {
    const control = () => dom.window.document.querySelector<HTMLElement>(`[aria-label="${label}"]`);
    await eventually(() => Boolean(control()), `visible control: ${label}`);
    control()?.click();
  };
  const reads = (path: string) => calls.filter((request) => request.path === path).length;
  const invalidate = () => {
    for (const stream of streams)
      stream.write('event: invalidate\ndata: {"taskId":"running","version":7}\n\n');
  };

  const rustListOrderSchema = z.object({
    view: z.string(),
    column: z.string().optional(),
    hideProject: z.boolean(),
    tasks: z.array(
      z.object({
        id: z.string(),
        version: z.number(),
        queuePriority: z.enum(["normal", "promoted"]),
      }),
    ),
  });
  type RustListOrderDetail = z.infer<typeof rustListOrderSchema>;
  const orderEvents: RustListOrderDetail[] = [];
  const orderListeners = new Set<() => void>();
  dom.window.addEventListener("nucleus:rust-list-order", (event: Event & { detail?: unknown }) => {
    const parsed = rustListOrderSchema.safeParse(event.detail);
    if (!parsed.success) return;
    orderEvents.push(parsed.data);
    for (const notify of orderListeners) notify();
  });
  const nextOrder = (
    afterCount: number,
    match: (detail: RustListOrderDetail) => boolean,
    message: string,
  ) =>
    new Promise<RustListOrderDetail>((resolve, reject) => {
      const check = () => {
        const found = orderEvents.slice(afterCount).find(match);
        if (!found) return false;
        clearTimeout(timer);
        orderListeners.delete(listener);
        resolve(found);
        return true;
      };
      const listener = () => {
        void check();
      };
      const timer = setTimeout(() => {
        orderListeners.delete(listener);
        reject(new Error(`Timed out waiting for ordering signal: ${message}`));
      }, HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS);
      if (check()) return;
      orderListeners.add(listener);
    });
  const waitForSelector = (query: string, message: string) =>
    new Promise<HTMLElement>((resolve, reject) => {
      const root = dom.window.document.body;
      const check = () => {
        const element = dom.window.document.querySelector<HTMLElement>(query);
        if (!element) return false;
        clearTimeout(timer);
        observer.disconnect();
        resolve(element);
        return true;
      };
      const observer = new dom.window.MutationObserver(() => {
        void check();
      });
      const timer = setTimeout(() => {
        observer.disconnect();
        reject(new Error(`Timed out waiting for ${message}`));
      }, HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS);
      if (check()) return;
      observer.observe(root, { childList: true, subtree: true, attributes: true });
    });

  assert.equal(calls.length, 0);
  Object.assign(dom.window, {
    matchMedia: () => Object.assign(new dom.window.EventTarget(), { matches: true }),
    fetch: fetcher,
    TextDecoder,
    TextEncoder,
    AbortController,
  });
  dom.window.eval(`(() => { ${bundle} })()`);
  await click("Queue, 26");
  await click("Show 1 more task");
  await eventually(() => !text().includes("1 more"), "overflow expands in its view");
  await click("Working, 1");
  // The card shows the task number alone; the project shows beside it.
  assert.equal(dom.window.document.querySelector('[aria-label^="Step Working:"]'), null);
  await click("#81");
  await eventually(() => text().includes(activity), "initial activity");
  const detail = dom.window.document.querySelector('[aria-label="Task detail"]');
  assert.ok(detail);
  assert.ok(detail.querySelector('[aria-label="Step Working: current · 13m"]'));
  assert.match(text(), /fixture-worker-model/);
  assert.match(text(), /fixture-review-model/);
  assert.match(
    detail.textContent ?? "",
    /Worker shares fixture-model with the reviewer: required worker profile/,
  );
  assert.ok(detail.querySelector('[aria-label="Step Review: todo · Round 2"]'));
  await eventually(() => text().includes("3m / 1h"), "task allowance");
  const beforeList = reads("/api/engine/tasks");
  const beforeDetail = reads("/api/engine/tasks/running");
  const beforeNext = reads("/api/engine/tasks/running/next");

  activity = "Testing the retry path";
  invalidate();
  await eventually(() => text().includes(activity), "a same-version frame refreshed activity");
  await click("Move, Move");
  assert.equal(dom.window.document.querySelector('[aria-label="Move: Done"]'), null);
  await click("Move: Reviewing, Check required");
  await eventually(
    () => text().includes("Try again when the command is ready"),
    "the engine reported pending",
  );
  assert.deepEqual(
    posts.map(({ command }) => command),
    [{ move: "reviewing" }],
  );
  activity = "Checking the final patch";
  moveReadiness = "ready";
  invalidate();
  await eventually(
    () => text().includes(activity),
    "a second frame at the same version also refreshed",
  );
  assert.ok(reads("/api/engine/tasks") > beforeList);
  assert.ok(reads("/api/engine/tasks/running") >= beforeDetail + 2);
  assert.ok(reads("/api/engine/tasks/running/next") >= beforeNext + 2);

  // One scrolling view: activity loads beside the overview, with no tab to open.
  await eventually(() => text().includes("Reviewer started"), "paged history is visible");
  assert.doesNotMatch(text(), /run ticket material/);
  await eventually(() => text().includes("Changes requested"), "the review outcome is visible");
  assert.match(text(), /Pull request opened/);
  assert.doesNotMatch(text(), /invalid response/);
  const beforeReconnect = {
    list: reads("/api/engine/tasks"),
    detail: reads("/api/engine/tasks/running"),
    next: reads("/api/engine/tasks/running/next"),
    history: reads("/api/engine/tasks/running/history?limit=30"),
  };
  for (const stream of streams) stream.end();
  await eventually(
    () =>
      reads("/api/engine/tasks") > beforeReconnect.list &&
      reads("/api/engine/tasks/running") > beforeReconnect.detail &&
      reads("/api/engine/tasks/running/next") > beforeReconnect.next &&
      reads("/api/engine/tasks/running/history?limit=30") > beforeReconnect.history,
    "reconnect refreshes the list and every visible read",
  );

  await click("Move, Move");
  await click("Move: Reviewing");
  await eventually(
    () => posts.filter(({ path }) => path === "/api/engine/tasks/running/commands").length === 2,
    "move posted",
  );
  assert.deepEqual(posts[1]?.command, { move: "reviewing" });
  const amendReady = () => {
    const button = dom.window.document.querySelector('[aria-label="Amend"]');
    return Boolean(
      button && button.getAttribute("aria-disabled") !== "true" && !button.hasAttribute("disabled"),
    );
  };
  await eventually(amendReady, "the move settled and Amend is available");
  await click("Amend");
  const briefField = () =>
    dom.window.document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Brief"]');
  await eventually(() => Boolean(briefField()), "brief editor opened");
  briefVersion++; // A second editor committed before this board received an invalidation.
  const draft = "My unsaved brief";
  briefText = draft + " "; // Even a trailing space is a different stored brief.
  const editBrief = (value: string) => {
    Object.getOwnPropertyDescriptor(dom.window.HTMLTextAreaElement.prototype, "value")!.set!.call(
      briefField(),
      value,
    );
    briefField()!.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
  };
  editBrief(draft);
  await eventually(() => text().includes("Reopen Amend"), "conflict reaches the editor");
  assert.deepEqual(posts[2]?.command, { amend: draft, briefVersion: 3 });
  assert.equal(briefField()?.value, draft);
  await click("Amend");
  await eventually(() => !briefField(), "stale editor closed");
  await click("Amend");
  await eventually(
    () => briefField()?.value === briefText,
    "editor reopened on the current version",
  );
  const replacement = "Line one\nLine two  ";
  loseAmendReply = true;
  editBrief(replacement);
  await eventually(
    () => text().includes("Not saved") && briefText === replacement,
    "save applied before reply loss",
  );
  await click("Retry");
  await eventually(
    () => text().includes("Saved") && !text().includes("Not saved"),
    "identical fresh readback acknowledges the save",
  );
  assert.equal(briefField()?.value, replacement);
  assert.equal(briefVersion, 5);
  editBrief("Another edit");
  await eventually(
    () => briefText === "Another edit" && amendReady(),
    "editor adopted the readback version",
  );
  assert.deepEqual(
    posts.slice(3).map((post) => post.command),
    [
      { amend: replacement, briefVersion: 4 },
      { amend: replacement, briefVersion: 4 },
      { amend: "Another edit", briefVersion: 5 },
    ],
  );
  await click("Amend");
  await click("Needs you, 2");
  await click("Blocked task, The worker could not finish. Try again?");
  await click("Try again");
  await eventually(
    () => posts.some(({ path }) => path === "/api/engine/tasks/blocked/commands"),
    "answer posted",
  );
  assert.deepEqual(posts[6]?.command, { answer: "retry" });
  await click("Closing, 1");
  await click("closing");
  await click("Recheck");
  await eventually(() => posts.length === 8, "the owner requested a recheck");
  assert.deepEqual(posts[7], {
    path: "/api/engine/tasks/closing/commands",
    command: { recheck: 7 },
  });
  const beforeHistoryFirst = orderEvents.length;
  await click("History, 26");
  const historyCards = () =>
    Array.from(
      dom.window.document.querySelectorAll('[aria-label^="history-"], [aria-label^="past-"]'),
      (card) => card.getAttribute("aria-label"),
    );
  const historyFirst = await nextOrder(
    beforeHistoryFirst,
    (detail) => detail.view === "history" && !detail.hideProject,
    "History first page",
  );
  assert.equal(historyFirst.tasks.length, 25);
  assert.equal(historyCards().length, 25);
  assert.deepEqual(historyCards().slice(0, 3), ["history-newest", "history-middle", "past-22"]);
  assert.ok(!historyCards().includes("history-oldest"));
  const beforeHistorySecond = orderEvents.length;
  await click("Show 1 more task");
  const historySecond = await nextOrder(
    beforeHistorySecond,
    (detail) => detail.view === "history" && !detail.hideProject && detail.tasks.length > 25,
    "History second page",
  );
  assert.equal(historySecond.tasks.length, 26);
  assert.equal(historyCards().length, 26);
  assert.deepEqual(
    historyCards().filter((label) => label?.startsWith("history-")),
    ["history-newest", "history-middle", "history-oldest"],
  );
  assert.equal(historyCards().at(-1), "history-oldest");

  assert.equal(posts.length, 8);
  const beforeQueue = orderEvents.length;
  await click("Queue, 26");
  const queueInitial = await nextOrder(
    beforeQueue,
    (detail) => detail.view === "queue" && !detail.hideProject,
    "Queue view settles",
  );
  const initialQueuedVersion = required(
    queueInitial.tasks.find((entry) => entry.id === "queued-0")?.version,
    "queued-0 initial version",
  );
  const promoteControl = await waitForSelector(
    '[aria-label="Promote queued-0"][data-testid="rust-priority-queued-0-promote-armed"]',
    "Promote control is armed",
  );
  const beforePromote = orderEvents.length;
  promoteControl.click();
  const promotedOrder = await nextOrder(
    beforePromote,
    (detail) =>
      detail.view === "queue" &&
      !detail.hideProject &&
      detail.tasks.some((entry) => entry.id === "queued-0" && entry.version > initialQueuedVersion),
    "promoted label and demote control appear on the queued card",
  );
  const promotedVersion = required(
    promotedOrder.tasks.find((entry) => entry.id === "queued-0")?.version,
    "queued-0 promoted version",
  );
  assert.equal(
    promotedOrder.tasks.find((entry) => entry.id === "queued-0")?.queuePriority,
    "promoted",
  );
  assert.ok(text().includes("Promoted"));
  const demoteControl = await waitForSelector(
    '[aria-label="Demote queued-0"][data-testid="rust-priority-queued-0-demote-armed"]',
    "Demote control is armed",
  );
  assert.deepEqual(posts[8], {
    path: "/api/engine/tasks/queued-0/commands",
    command: { promote: null },
  });
  const beforeDemote = orderEvents.length;
  demoteControl.click();
  const demotedOrder = await nextOrder(
    beforeDemote,
    (detail) =>
      detail.view === "queue" &&
      !detail.hideProject &&
      detail.tasks.some((entry) => entry.id === "queued-0" && entry.version > promotedVersion),
    "demote returns the queued card to normal order",
  );
  assert.equal(
    demotedOrder.tasks.find((entry) => entry.id === "queued-0")?.queuePriority,
    "normal",
  );
  assert.ok(!text().includes("Promoted"));
  await waitForSelector(
    '[aria-label="Promote queued-0"][data-testid="rust-priority-queued-0-promote-armed"]',
    "Promote control returns after demote",
  );
  assert.deepEqual(posts[9], {
    path: "/api/engine/tasks/queued-0/commands",
    command: { demote: null },
  });
  authorityCold = true;
  await assert.rejects(createRustBoardTransport(fetcher).command("running", { hold: "Fixture" }), {
    message: "planner authority is not yet known. Retry shortly.",
  });
  assert.deepEqual(
    calls.filter((call) => call.authorization).map((call) => call.path),
    ["/api/engine/pair"],
  );
  assert.ok(
    calls
      .filter(({ path }) => path !== "/api/engine/pair")
      .every(({ authorization, cookie }) => !authorization && cookie === "board_session=fixture"),
  );

  // Only a stream event should refresh a settled task.
  await eventually(
    () =>
      streams.size === 1 && rows.find((row) => row.identity.id === "blocked")?.question === null,
    "answer applied",
  );
  await new Promise((resolve) => setTimeout(resolve, 50));
  const size = calls.length;
  await new Promise((resolve) => setTimeout(resolve, 4200));
  assert.equal(calls.length, size, "the Rust list and detail do not poll");
});

void test("typed Board commands match Rust serde shapes and pending is a single write", async () => {
  const commands: RustCommand[] = [
    { move: "closing" },
    { answer: { work: "Use the compact layout" } },
    { answer: "retry" },
    { answer: { accept: { head, reason: "Manually reviewed" } } },
    "cancel",
    { amend: "Updated brief", briefVersion: 3 },
    { recheck: 7 },
    { promote: null },
    { demote: null },
    { hold: "Hold for proof" },
    { done: { reason: "Audit reported" } },
    "release",
  ];
  const sent: unknown[] = [];
  const transport = createRustBoardTransport(async (url, options) => {
    assert.equal(url, "/api/engine/tasks/fixture/commands");
    assert.equal(options?.method, "POST");
    sent.push(JSON.parse(String(options.body)));
    return Response.json({ status: "pending", version: 7 }, { status: 202 });
  });
  for (const command of commands)
    assert.deepEqual(await transport.command("fixture", command), {
      status: "pending",
      version: 7,
    });
  assert.deepEqual(sent, commands);
});

void test("tearing down the live stream cancels its reader and stops reconnecting", async () => {
  const probe = liveStreamProbe();
  const { board, states } = liveStreamBoard();
  const abort = new AbortController();
  const listening = listenForRustChanges(
    () => {},
    abort.signal,
    board,
    createRustBoardTransport(probe.fetcher),
  );
  await flushTurns();
  assert.deepEqual(states, ["live"]);
  abort.abort();
  await listening;
  assert.deepEqual(probe.cancels, [1], "teardown cancels the read that abort settled");
  assert.equal(probe.signals[0]?.aborted, true);
  await flushTurns();
  assert.equal(probe.fetches(), 1, "teardown does not reconnect");
  assert.deepEqual(states, ["live"], "teardown does not report a retry");
});

void test("a missed heartbeat cancels the stalled read and reconnects once", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const probe = liveStreamProbe();
  const { board, states, observed } = liveStreamBoard();
  const abort = new AbortController();
  const listening = listenForRustChanges(
    () => {},
    abort.signal,
    board,
    createRustBoardTransport(probe.fetcher),
  );
  await flushTurns();
  assert.deepEqual(states, ["live"]);
  t.mock.timers.tick(44_999);
  await flushTurns();
  assert.deepEqual(probe.cancels, [], "an idle stream keeps its read open inside the window");
  t.mock.timers.tick(1);
  await flushTurns();
  assert.deepEqual(probe.cancels, [1], "the missed heartbeat cancels the stalled read");
  assert.deepEqual(states, ["live", "retrying"]);
  assert.equal(probe.signals[0]?.aborted, true);
  t.mock.timers.tick(3000);
  await flushTurns();
  assert.equal(probe.fetches(), 2, "the expired attempt reconnects once");
  assert.deepEqual(states, ["live", "retrying", "live"]);
  probe.controllers[1]!.enqueue(new TextEncoder().encode("event: refresh\ndata: {}\n\n"));
  await flushTurns();
  assert.equal(
    observed.resyncs,
    2,
    "each opened stream resyncs the board, and its opening marker adds no second read",
  );
  t.mock.timers.tick(44_000);
  await flushTurns();
  probe.controllers[1]!.enqueue(new TextEncoder().encode(": keepalive\n\n"));
  await flushTurns();
  t.mock.timers.tick(44_999);
  await flushTurns();
  assert.equal(states.at(-1), "live", "a frame inside the window replaces the deadline");
  t.mock.timers.tick(1);
  await flushTurns();
  assert.equal(states.at(-1), "retrying", "the replacement stream still expires when it stalls");
  abort.abort();
  await listening;
  assert.deepEqual(probe.cancels, [1, 2], "each attempt cancels the read it opened");
});

void test("a busy stream keeps one reader, one abort negotiation and one cancel", async () => {
  const chunks = 500;
  const cancels: number[] = [];
  let delivered = 0;
  const fetcher: typeof fetch = () =>
    Promise.resolve(
      new Response(
        new ReadableStream<Uint8Array>({
          pull(controller) {
            if (delivered === chunks) return new Promise<void>(() => {});
            controller.enqueue(
              new TextEncoder().encode(
                `event: invalidate\ndata: {"taskId":"fixture","version":${delivered++}}\n\n`,
              ),
            );
            return undefined;
          },
          cancel: () => {
            cancels.push(1);
          },
        }),
      ),
    );
  const invalidations: (string | undefined)[] = [];
  const abort = new AbortController();
  const nativeRace = Promise.race;
  let negotiations = 0;
  Promise.race = ((values: Iterable<unknown>) => {
    negotiations++;
    return nativeRace.call(Promise, [...values]);
  }) as typeof Promise.race;
  try {
    const listening = listenForRustChanges(
      (id) => invalidations.push(id),
      abort.signal,
      liveStreamBoard().board,
      createRustBoardTransport(fetcher),
    );
    await eventually(() => invalidations.length === chunks, "every chunk reaches the board");
    abort.abort();
    await listening;
  } finally {
    Promise.race = nativeRace;
  }
  assert.deepEqual(
    [...new Set(invalidations)],
    ["fixture"],
    "every chunk is decoded once through the same reader",
  );
  assert.deepEqual(cancels, [1], "teardown cancels the one open reader");
  // A shared abort promise that each chunk races keeps one reaction on it for
  // the life of the stream. Count the races this stream starts, not the chunks
  // it reads: the abort negotiation must not scale with traffic.
  assert.ok(
    negotiations <= 4,
    `the stream negotiated abort ${negotiations} times for ${chunks} chunks`,
  );
});

void test("the standalone bundle is the shared web board on the Rust routes and refreshes on push", async (t) => {
  const root = await mkdtemp(join(process.env.TMPDIR!, "engine-board-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const { buildEngineBoard } = await (new Function(
    "return import('../scripts/build-web.mjs')",
  )() as Promise<{ buildEngineBoard(path: string): Promise<void> }>);
  await buildEngineBoard(root);
  const script = await readFile(join(root, "app.js"), "utf8");
  const token = "a".repeat(64);
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1:4319/#token=" + token,
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const writes: Array<{
    path: string;
    body: { revision: string; value: Record<string, unknown> };
  }> = [];
  const requests: string[] = [];
  let taskPhase: RustTask["phase"] = "queued";
  let workerRunning = false;
  const now = 1_800_000_000_000;
  let clock = now;
  let laneDocument = {
    key: "delivery",
    version: 1,
    title: "Delivery",
    aim: "Ship the fixture",
    document: "# First fixture",
    status: "open",
  };
  const laneHistory: Array<{
    sequence: number;
    actor: string;
    atMs: number;
    action: string;
    snapshot: unknown;
  }> = [
    {
      sequence: 1,
      actor: "First planner",
      atMs: now - 120_000,
      action: "put",
      snapshot: { ...laneDocument },
    },
  ];
  dom.window.Date.now = () => clock;
  let operator = true;
  let pausedGroups = ["fixture team"];
  let fixtureModel = "gpt-6-luna";
  let usageCount = 49;
  let resetAt: number | undefined;
  let decisionOpen = true;
  let decisionTaskLinked = false;
  let damagedDecision = true;
  let damagedProject = true;
  let decisionQuestion = "Which route should we take?";
  let itemBody = "Fixture body";
  let reconnectGate: Promise<void> | undefined;
  let answeredOption: string | null = null;
  const decision = () => ({
    id: "fixture-decision",
    projectId: "fixture",
    author: "Fixture planner",
    question: decisionQuestion,
    task: decisionTaskLinked ? { taskId: "board-task", taskVersion: 7 } : undefined,
    createdAtMs: now,
    options: [
      { id: "first", label: "Same label" },
      { id: "second", label: " Same label " },
      { id: "third", label: "Third" },
      { id: "fourth", label: "Fourth" },
    ],
    answer:
      answeredOption === null
        ? null
        : {
            optionId: answeredOption,
            note: null,
            author: "Fixture operator",
            answeredAtMs: now,
          },
  });
  let projectArchived = false;
  let projectArchiveAudit: {
    project: string;
    action: "archive";
    actor: string;
    actorLabel?: string;
    reason: string;
    atMs: number;
  } | null = null;
  const fixtureArchiveAtMs = 1_796_173_500_000;
  let projectRemoved = false;
  let removalWrites = 0;
  const boundRepository = "example/bound-control";
  const boundTitle = "Native Control";
  const longLead =
    "A lead title long enough to overflow the sidebar and verify that the entire record title is available on hover and in detail";
  const parkReason = "Paused until the dependency ships.";
  const parkedLead = "Parked lead between open leads";
  const parkedCut = "Parked papercut between open papercuts";
  const secondCut = "A second open papercut";
  const leadItem = (id: string, title: string, origin: string) => ({
    id,
    title,
    repositories: [origin],
    kind: "lead",
    author: "Fixture planner",
    body: itemBody,
    lanes: [],
    state: "open",
    version: 3,
    createdAtMs: now - 4 * 3_600_000,
    updatedAtMs: now - 36 * 60_000,
  });
  const papercut =
    "A papercut title long enough to verify the sidebar ellipsis and the browser’s built-in full-title hover";
  let editableCut = {
    ...leadItem("second-cut", secondCut, boundRepository),
    kind: "papercut",
    version: 11,
    lanes: ["delivery"],
  };
  const papercutWrites: Array<{
    path: string;
    body: { version: number; title: string; body: string; lanes: string[] };
  }> = [];
  let held = {
    ...task("held-task", "queued", "board-fixture#81"),
    number: 81,
    reference: "board-fixture#81",
    title: "Held task",
    wait: "hold",
    hold: { reason: "Wait for the schema review. Then continue with the API." },
    stateLabel: "Held by planner",
    stateSinceMs: now - 3 * 3_600_000 - 60_000,
    lifecycle: {
      ...task("held-task", "queued").lifecycle,
      admittedAtMs: now - 3 * 3_600_000 - 60_000,
    },
  };
  let dispatch = {
    usage: "normal",
    usageUntilMs: null as number | null,
    heavySlots: 2,
    totalSlots: 2,
    projectDefaultSlots: 2,
    projectSlotOverrides: {},
    mode: "running",
  };
  let dispatchSaveError: string | null = null;
  let dispatchVersion = 0;
  let stream: ReadableStreamDefaultController<Uint8Array> | undefined;
  let closeStream: (() => void) | undefined;
  const snap = <T>(value: T, revision: string) => ({
    value,
    revision,
    configured: true,
  });
  let fixtureOrigin = "example/board-fixture";
  const fixtureProject = () => ({
    name: "Fixture project",
    archived: projectArchived,
    repositories: [
      { origin: fixtureOrigin, path: "/work/fixture", base: "main" },
      {
        origin: boundRepository,
        path: "/work/bound",
        base: "main",
        hostProject: "fixture-bound",
        hostProjectTitle: boundTitle,
      },
    ],
  });
  const scratchOverride = "/custom/run-scratch";
  let activePlacement: "internal" | "barge" = "internal";
  const githubPath = "/settings/github-accounts";
  const reviewer = {
    host: "github.com",
    userId: "27",
    login: "fixture-reviewer",
  };
  const reviewerId = "github.com:27";
  const githubCalls: Array<{ method: string; route: string; body?: unknown }> = [];
  let githubSettings = {
    revision: "github-1",
    accounts: [] as Array<typeof reviewer & { presence: "present" | "missing" | "unavailable" }>,
    reviewerAccountId: null as string | null,
    workerAccountId: null as string | null,
    canSignIn: false,
  };
  let githubFlow: "starting" | "waiting" | "confirm" | "failed" = "starting";
  let githubFlowCount = 0;
  let invalidGitHubResponse = false;
  let githubSignOutGate: Promise<void> | undefined;
  const mcpPath = "/settings/mcp-tokens";
  let mcpTokens: Array<{
    id: string;
    name: string;
    createdAtMs: number;
    lastUsedAtMs: number | null;
    revokedAtMs: number | null;
  }> = [];
  const githubFlowView = () => {
    const id = `fixture-flow-${githubFlowCount}`;
    switch (githubFlow) {
      case "starting":
        return { id, status: githubFlow };
      case "waiting":
        return {
          id,
          status: githubFlow,
          verificationUri: "https://github.com/login/device",
          userCode: "ABCD-EFGH",
        };
      case "confirm":
        return { id, status: githubFlow, account: reviewer };
      case "failed":
        return {
          id,
          status: githubFlow,
          message: "GitHub sign-in expired. Start again.",
        };
    }
  };
  let storage: ReturnType<typeof storageView.parse>["settings"]["value"] = {
    enabled: true,
    placement: "internal",
    workRoot: null,
    scratchRoot: scratchOverride,
    buildsRoot: null,
    logRoot: null,
    retention: { keepNewest: 5, maxAgeDays: null },
  };
  const views = {
    profiles: () => ({
      ...snap(
        {
          profiles: [
            {
              name: "Fixture worker",
              group: "fixture team",
              selection: {
                id: "fixture-worker",
                provider: "codex",
                model: fixtureModel,
                effort: "high",
                capability: "worker",
                weight: "default",
              },
            },
          ],
          pausedGroups,
        },
        "profiles-1",
      ),
      effectiveGroups: { "fixture-worker": "fixture team" },
    }),
    dispatch: () => snap(dispatch, `dispatch-${dispatchVersion}-${dispatch.heavySlots}`),
    projects: () => ({
      settings: snap(
        { projects: projectRemoved ? {} : { fixture: fixtureProject() } },
        projectRemoved ? "projects-removed" : "projects-1",
      ),
      resolvedPlanners: { fixture: "fixture-planner" },
      archives: projectArchived && projectArchiveAudit ? { fixture: projectArchiveAudit } : {},
    }),
    hosts: () => ({
      settings: snap({ t3: null }, "hosts-1"),
      active: { endpoint: "http://127.0.0.1:3773/", status: "reachable" },
    }),
    storage: () => {
      const barge = activePlacement === "barge";
      return {
        settings: snap(storage, "storage-" + storage.placement),
        active: {
          home: "/e",
          placement: activePlacement,
          databaseRoot: "/e/db",
          workRoot: barge ? "/pool/worktrees/nucleus" : "/e/work",
          buildsRoot: barge ? "/pool/builds/nucleus" : "/e/builds",
          scratchRoot: scratchOverride,
          backupRoot: "/e/backups",
          logRoot: "/e/logs",
          ...(barge
            ? {
                bargePaths: {
                  worktrees: "/pool/worktrees/nucleus",
                  builds: "/pool/builds/nucleus",
                },
              }
            : {}),
        },
        backups: {
          complete: true,
          issues: 0,
          verified: [{ id: "db-copy", createdAt: "2026-11-01T00:00:00Z" }],
        },
        configBackups: {
          complete: false,
          issues: 1,
          verified: [{ id: "config-copy", createdAt: "2026-11-02T00:00:00Z" }],
        },
      };
    },
  };
  let emptyTaskList = true;
  let includeCancelledPr = false;
  let failTaskList = false;
  let hostThemeAvailable = true;
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    requests.push(path);
    const headers = new Headers(init?.headers);
    assert.equal(headers.get("x-nucleus-board"), "1");
    if (path === "/api/engine/pair") {
      assert.equal(init?.method, "POST");
      assert.equal(headers.get("authorization"), "Bearer " + token);
      assert.equal(dom.window.location.hash, "");
      return new Response(null, { status: 204 });
    }
    assert.equal(headers.get("authorization"), null);
    if (path === "/api/engine/events") {
      await reconnectGate;
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          stream = controller;
          let closed = false;
          closeStream = () => {
            if (closed) return;
            closed = true;
            controller.close();
          };
          init?.signal?.addEventListener("abort", closeStream, { once: true });
          controller.enqueue(new TextEncoder().encode("event: refresh\ndata: {}\n\n"));
        },
      });
      return new Response(body);
    }
    if (path === "/api/engine/session")
      return Response.json({
        id: operator ? "operator-session" : "planner-session",
        canEditSettings: operator,
      });
    if (path === "/api/engine/theme")
      return Response.json({
        theme: hostThemeAvailable
          ? {
              settings: { defaultTheme: "t3-code", defaultAppearance: "dark" },
              theme: {
                id: "t3-code",
                appearance: "dark",
                colors: {
                  text: "#f5f5f5",
                  textMuted: "#a3a3a3",
                  secondaryLabel: "#818181",
                  sidebar: "#000000",
                  surfaceRaised: "#111111",
                  sidebarRowHover: "#111111",
                  sidebarRowSelected: "#111111",
                },
              },
            }
          : null,
      });
    if (path === "/api/engine/profiles/usage") {
      const empty = { counts: {}, groups: {}, sample: 0 };
      const counts = { "fixture-worker": usageCount };
      const groups = { "fixture team": usageCount };
      const recorded = { counts, groups, sample: Math.min(50, usageCount) };
      return Response.json({
        recent: recorded,
        worker: recorded,
        reviewer: empty,
        totals: counts,
        groupTotals: groups,
        limitedGroups: resetAt ? { "fixture team": resetAt } : {},
      });
    }
    if (path === "/api/engine/profiles/catalog")
      return Response.json({
        providers: nightlyProviders(),
        readAtMs: 1_790_000_000_000,
        status: "current",
      });
    if (path.startsWith("/api/engine/tasks")) {
      const card = {
        ...task("board-task", taskPhase, "board-fixture#80"),
        number: 80,
        title: "Standalone task",
        lanes: ["delivery"],
        lifecycle: {
          ...task("board-task", taskPhase).lifecycle,
          admittedAtMs: taskPhase === "queued" ? now - 4 * 60_000 : now - 12 * 60_000,
        },
        stateLabel:
          taskPhase === "queued" ? "Waiting for capacity" : workerRunning ? "Working" : "Working*",
        stateSinceMs: taskPhase === "queued" ? null : now - 12 * 60_000,
        latestEventAtMs: now - 4 * 60_000,
        wait: taskPhase === "queued" ? "capacity" : workerRunning ? "running" : "hold",
        hold:
          taskPhase === "queued" || workerRunning
            ? null
            : { reason: "Wait before dispatching again." },
      };
      if (taskPhase === "working") {
        card.lifecycle.steps = card.lifecycle.steps.map((step) => {
          if (step.key === "working")
            return {
              ...step,
              enteredAtMs: now - 12 * 60_000,
              activeSinceMs: now,
            };
          if (step.key === "review") return { ...step, elapsedMs: 430_000 };
          return step;
        });
      }
      if (path === "/api/engine/tasks/board-task") {
        return Response.json({
          ...card,
          createdAtMs: now,
          brief: { text: "Fixture brief", version: 1 },
          pullRequest: null,
          verdict: null,
          run: null,
        });
      }
      if (path === "/api/engine/tasks/board-task/next")
        return Response.json({ ...card, commands: [] });
      assert.equal(path, "/api/engine/tasks");
      if (failTaskList) return new Response("Fixture task read failed", { status: 503 });
      if (emptyTaskList) return Response.json([]);
      const completedPr = {
        ...task("finished-pr", "done", "board-fixture#79"),
        attention: "finished" as const,
        title: "Completed PR fixture",
        lanes: ["delivery"],
        pullRequest: {
          url: "https://github.com/example/board-fixture/pull/79",
          head,
        },
      };
      completedPr.lifecycle.finishedAtMs = now - 1_800_000;
      const completedReport = {
        ...task("finished-report", "done", "board-fixture#78"),
        attention: "finished" as const,
        title: "Completed report fixture",
        lanes: ["delivery"],
        pullRequest: null,
      };
      completedReport.lifecycle.finishedAtMs = now - 3_600_000;
      const completed = task("finished-task", "done", "board-fixture#77");
      completed.attention = "finished";
      completed.lifecycle.finishedAtMs = now - 7_200_000;
      const cancelledPr = {
        ...task("cancelled-pr", "cancelled", "board-fixture#82"),
        attention: "finished" as const,
        title: "Cancelled PR fixture",
        lanes: ["delivery"],
        pullRequest: {
          url: "https://github.com/example/board-fixture/pull/82",
          head,
        },
      };
      cancelledPr.lifecycle.finishedAtMs = now - 900_000;
      const customPr = {
        ...task("custom-pr", "done", "board-fixture#76"),
        attention: "finished" as const,
        title: "Custom PR fixture",
        lanes: ["delivery"],
        pullRequest: { url: "https://example.invalid/custom/change", head },
      };
      customPr.lifecycle.finishedAtMs = now - 10_800_000;
      return Response.json([
        card,
        held,
        completedPr,
        completedReport,
        { ...completed, title: "Completed fixture", lanes: ["delivery"] },
        customPr,
        ...(includeCancelledPr ? [cancelledPr] : []),
      ]);
    }
    if (path === "/api/engine/settings/projects/fixture/removal") {
      assert.ok(operator);
      const project = fixtureProject();
      if (init?.method !== "POST") {
        return Response.json({
          project,
          digest: "confirmed-project-revision",
          tasks: [],
          checkoutCleanups: [],
        });
      }
      const body = JSON.parse(String(init.body));
      assert.deepEqual(body, {
        digest: "confirmed-project-revision",
        reason: "Fixture retired",
      });
      removalWrites += 1;
      projectRemoved = true;
      return Response.json({
        repositories: project.repositories.map(({ origin, path }) => ({
          origin,
          path,
        })),
        removedAtMs: now,
      });
    }
    if (path.startsWith("/api/engine" + githubPath)) {
      assert.ok(operator, "planner sessions make no GitHub settings requests");
      const route = path.slice(("/api/engine" + githubPath).length);
      const method = init?.method ?? "GET";
      const body: unknown = init?.body ? JSON.parse(String(init.body)) : undefined;
      githubCalls.push({ method, route, body });
      if (method === "GET" && route === "")
        return Response.json(
          invalidGitHubResponse
            ? { ...githubSettings, refreshToken: "fixture-unexpected-secret" }
            : githubSettings,
        );
      if (method === "POST" && route === "/sign-in") {
        assert.deepEqual(body, {});
        githubFlowCount += 1;
        githubFlow = "starting";
        return Response.json(githubFlowView());
      }
      if (method === "PUT" && route === "/reviewer") {
        const next = githubSettings.reviewerAccountId === null ? reviewerId : null;
        assert.deepEqual(body, {
          revision: githubSettings.revision,
          accountId: next,
        });
        githubSettings = {
          ...githubSettings,
          revision: githubSettings.revision + "-changed",
          reviewerAccountId: next,
        };
        return Response.json(githubSettings);
      }
      if (method === "POST" && route === "/accounts/github.com%3A27/sign-out") {
        assert.deepEqual(body, { revision: githubSettings.revision });
        assert.equal(githubSettings.workerAccountId, null);
        await githubSignOutGate;
        githubSettings = {
          ...githubSettings,
          revision: githubSettings.revision + "-signed-out",
          accounts: [],
          reviewerAccountId: null,
        };
        return Response.json(githubSettings);
      }
      if (method === "GET" && route === `/flows/fixture-flow-${githubFlowCount}`)
        return Response.json(githubFlowView());
      if (method === "DELETE" && route === `/flows/fixture-flow-${githubFlowCount}`) {
        assert.equal(body, undefined);
        return new Response(null, { status: 204 });
      }
      if (method === "POST" && route === `/flows/fixture-flow-${githubFlowCount}/confirm`) {
        assert.deepEqual(body, { revision: githubSettings.revision });
        githubSettings = {
          ...githubSettings,
          revision: githubSettings.revision + "-confirmed",
          accounts: [{ ...reviewer, presence: "present" }],
          reviewerAccountId: reviewerId,
        };
        return Response.json(githubSettings);
      }
      assert.fail("Unexpected GitHub settings request " + method + " " + route);
    }
    if (path.startsWith("/api/engine" + mcpPath)) {
      assert.ok(operator, "planner sessions make no MCP token settings requests");
      const route = path.slice(("/api/engine" + mcpPath).length);
      const method = init?.method ?? "GET";
      const body: unknown = init?.body ? JSON.parse(String(init.body)) : undefined;
      if (method === "GET" && route === "") return Response.json(mcpTokens);
      if (method === "POST" && route === "") {
        const name = (body as { name: string }).name.trim();
        const created = {
          id: `tok-${mcpTokens.length + 1}`,
          name,
          createdAtMs: now,
          lastUsedAtMs: null,
          revokedAtMs: null,
        };
        mcpTokens = [...mcpTokens, created];
        return Response.json({ ...created, token: `nmcp_${"b".repeat(64)}` });
      }
      const revokeMatch = /^\/([^/]+)\/revoke$/.exec(route);
      if (method === "POST" && revokeMatch) {
        let updated: (typeof mcpTokens)[number] | undefined;
        mcpTokens = mcpTokens.map((entry) => {
          if (entry.id === revokeMatch[1]) {
            updated = { ...entry, revokedAtMs: now + 1_000 };
            return updated;
          }
          return entry;
        });
        return Response.json(updated);
      }
      assert.fail("Unexpected MCP token request " + method + " " + route);
    }
    const domain = /^\/api\/engine\/settings\/(\w+)$/.exec(path)?.[1] as
      | keyof typeof views
      | undefined;
    if (domain) {
      if (init?.method === "PUT") {
        const body = JSON.parse(String(init.body));
        writes.push({ path, body });
        if (domain === "dispatch") {
          dispatch = body.value;
          dispatchVersion += 1;
        }
        if (domain === "storage") storage = body.value;
        if (domain === "profiles") {
          pausedGroups = body.value.pausedGroups;
          fixtureModel = body.value.profiles[0].selection.model;
        }
        if (domain === "projects") {
          projectArchived = body.value.projects.fixture.archived;
          projectArchiveAudit = projectArchived
            ? {
                project: "fixture",
                action: "archive",
                actor: "fixture-operator",
                actorLabel: "Operator",
                reason: "Changed in project settings",
                atMs: fixtureArchiveAtMs,
              }
            : null;
        }
        stream?.enqueue(new TextEncoder().encode("event: settings\ndata: {}\n\n"));
        if (domain === "dispatch" && dispatchSaveError) {
          const error = dispatchSaveError;
          dispatchSaveError = null;
          return Response.json({ error }, { status: 503 });
        }
      }
      const view = views[domain]();
      if (domain === "projects" && init?.method !== "PUT" && damagedProject) {
        const projects = views.projects();
        return Response.json({
          ...projects,
          settings: {
            ...projects.settings,
            value: {
              ...projects.settings.value,
              projects: { ...projects.settings.value.projects, damaged: {} },
            },
          },
        });
      }
      return Response.json(view);
    }
    if (path === "/api/engine/planning/fixture/milestones") return Response.json([]);
    if (path === "/api/engine/planning/fixture/plan")
      return Response.json({
        version: 1,
        idle: false,
        lanes: [
          {
            key: "delivery",
            horizon: "now",
            doneWhen: "",
            statusNote: "In progress",
          },
        ],
        documents: [laneDocument],
      });
    if (path === "/api/engine/planning/fixture/history/lane/delivery")
      return Response.json(laneHistory);
    if (path === "/api/engine/planning/fixture/lanes/delivery" && init?.method === "PUT") {
      const input = JSON.parse(String(init.body)) as {
        version: number;
        document: string;
      };
      assert.equal(input.version, laneDocument.version);
      laneDocument = {
        ...laneDocument,
        version: laneDocument.version + 1,
        document: input.document,
      };
      laneHistory.push({
        sequence: 2,
        actor: "Second planner",
        atMs: clock,
        action: "put",
        snapshot: { ...laneDocument },
      });
      return Response.json(laneDocument);
    }
    if (path === "/api/engine/planning/fixture/items")
      return Response.json([
        leadItem("unbound", longLead, "example/board-fixture"),
        {
          ...leadItem("parked-lead", parkedLead, boundRepository),
          state: "parked",
          reason: parkReason,
        },
        leadItem("bound", "Lead with a saved T3 title", boundRepository),
        {
          ...leadItem("mixed", "Lead spanning mixed bindings", boundRepository),
          repositories: [boundRepository, "example/board-fixture"],
        },
        {
          ...leadItem("cut", papercut, "example/board-fixture"),
          kind: "papercut",
          updatedAtMs: null,
          version: 22,
        },
        {
          ...leadItem("parked-cut", parkedCut, boundRepository),
          kind: "papercut",
          state: "parked",
          reason: parkReason,
          version: 21,
        },
        editableCut,
      ]);
    if (path.startsWith("/api/engine/planning/fixture/history/item/")) return Response.json([]);
    if (init?.method === "PUT" && path.startsWith("/api/engine/planning/fixture/items/")) {
      const body = JSON.parse(String(init.body));
      papercutWrites.push({ path, body });
      assert.equal(path, "/api/engine/planning/fixture/items/second-cut");
      // The engine refuses an edit at any version but the current one.
      if (body.version !== editableCut.version)
        return Response.json({ error: "planning record conflict" }, { status: 409 });
      editableCut = {
        ...editableCut,
        ...body,
        version: body.version + 1,
        updatedAtMs: now,
      };
      return Response.json(editableCut);
    }
    if (
      path === "/api/engine/planning/fixture/decisions" ||
      path === "/api/engine/planning/fixture/decisions?pending=true"
    )
      return Response.json([
        ...(decisionOpen ? [decision()] : []),
        ...(damagedDecision ? [{ id: "damaged-decision" }] : []),
      ]);
    if (path === "/api/engine/planning/fixture/decisions/fixture-decision/answer") {
      assert.equal(init?.method, "POST");
      const answer = JSON.parse(String(init.body)) as {
        optionId: string;
        note: string | null;
      };
      assert.deepEqual(answer, { optionId: "second", note: null });
      answeredOption = answer.optionId;
      return Response.json(decision());
    }
    assert.fail("Unexpected standalone route " + path);
  };
  const systemTheme = Object.assign(new dom.window.EventTarget(), {
    matches: true,
  });
  Object.assign(dom.window, {
    innerWidth: 1280,
    matchMedia: () => systemTheme,
    fetch: fetcher,
    TextDecoder,
    TextEncoder,
    AbortController,
  });
  Object.defineProperty(dom.window, "crypto", { value: webcrypto });
  // The fixture uses literal hex colours. JSDOM has no canvas implementation.
  Object.defineProperty(dom.window.HTMLCanvasElement.prototype, "getContext", {
    value: () => ({ fillStyle: "" }),
  });
  const selector = (label: string) =>
    dom.window.document.querySelector<HTMLElement>(`[aria-label="${label}"]`);
  const click = async (label: string) => {
    await eventually(() => Boolean(selector(label)), "visible control: " + label);
    selector(label)?.click();
  };
  const text = () => dom.window.document.body.textContent ?? "";
  const count = (route: string) => requests.filter((path) => path === "/api/engine" + route).length;
  const emit = (event: string, value: object = {}) =>
    stream!.enqueue(
      new TextEncoder().encode(`event: ${event}\ndata: ${JSON.stringify(value)}\n\n`),
    );
  const wait = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));
  dom.window.eval(`(() => { ${script} })()`);
  const planningReads = () => requests.filter((path) => path.startsWith("/api/engine/planning/"));
  const menuCounts = ["Planning, 1 open lanes", "Leads, 4", "Papercuts, 3", "Needs you, 1"];
  await eventually(
    () => menuCounts.every((label) => Boolean(selector(label))),
    "planning and decision counts settle before any navigation",
  );
  assert.ok(stream, "the board subscribed to engine changes");
  const initialPlanningReads = ["decisions?pending=true", "items", "milestones", "plan"].map(
    (key) => `/api/engine/planning/fixture/${key}`,
  );
  assert.deepEqual(
    planningReads().sort(),
    initialPlanningReads,
    "one store read per collection in scope",
  );
  const notices = () =>
    [...dom.window.document.querySelectorAll('[role="alert"]')].map(
      (alert) => alert.textContent ?? "",
    );
  assert.ok(
    notices().some(
      (message) =>
        message.includes("Project damaged") &&
        message.includes("fixture decision damaged-decision"),
    ),
  );
  const taskReads = () => count("/tasks");
  // Let the startup resync settle before observing the steady-state window.
  await wait(150);
  const routes = ["/tasks", "/profiles/usage", "/settings/projects", "/settings/storage"];
  const beforeIdle = routes.map(count);
  assert.deepEqual(
    beforeIdle,
    [1, 0, 4, 0],
    "entry reads the task list and discovers projects independently for each Planning collection, never Storage",
  );
  for (let i = 0; i < 5; i++) {
    emit("invalidate", { taskId: "board-task", version: 8, detailOnly: true });
    await wait(1000);
  }
  const idleReads = routes.map(
    (route, i) => count(route) - required(beforeIdle[i], `the idle count for ${route}`),
  );
  t.diagnostic(
    "5s idle with detail events: " +
      JSON.stringify(Object.fromEntries(routes.map((route, i) => [route, idleReads[i]]))),
  );
  assert.deepEqual(idleReads, [0, 0, 0, 0]);
  assert.deepEqual(
    planningReads().sort(),
    initialPlanningReads,
    "idle and task activity make no collection reads",
  );
  // Empty and populated /tasks responses use the same list and navigation.
  await click("Queue, 0");
  await eventually(
    () => text().includes("Nothing here."),
    "an empty Rust queue shows its empty state",
  );
  assert.equal(selector("#80, Standalone task"), null);
  emptyTaskList = false;
  emit("invalidate", { taskId: "board-task", version: 8 });
  await eventually(
    () => Boolean(selector("Queue, 2")),
    "the populated Rust queue updates its count",
  );
  await click("Queue, 2");
  decisionOpen = false;
  damagedDecision = false;
  emit("decisions");
  await eventually(
    () => !text().includes("damaged-decision"),
    "a successful read clears the record warning",
  );
  assert.ok(notices().some((message) => message.includes("Project damaged")));
  damagedProject = false;
  await eventually(
    () => Boolean(selector("Needs you, 0")),
    "a decision change updates the menu outside Needs you",
  );
  assert.deepEqual(planningReads().slice(4), [initialPlanningReads[0]]);
  const beforeSourceEdit = taskReads();
  emit("planning");
  await eventually(
    () => taskReads() > beforeSourceEdit,
    "a source item edit refreshes task lane membership",
  );
  await eventually(
    () => planningReads().length >= 8,
    "a planning change refreshes plans and items",
  );
  assert.deepEqual(planningReads().slice(5).sort(), initialPlanningReads.slice(1));
  await eventually(() => text().includes("Standalone task"), "task title renders");
  const header = (card: HTMLElement, state: string, age: string) => {
    const ageText = [...card.querySelectorAll("div")].find(
      (node) => node.childElementCount === 0 && node.textContent === age,
    );
    assert.ok(ageText?.parentElement, age);
    assert.equal(ageText.parentElement.lastElementChild, ageText);
    assert.ok(!ageText.parentElement.textContent?.includes(state));
    return ageText.parentElement;
  };
  const heldCard = selector("#81, Held task")!;
  assert.ok(heldCard, "the production list renders the numbered card");
  const heldHeader = header(heldCard, "Held by planner", "3h ago");
  assert.match(heldHeader.textContent ?? "", /^#81/);
  assert.doesNotMatch(heldHeader.textContent ?? "", /Held task|schema review/);
  assert.match(heldCard.textContent ?? "", /Held taskHeld by planner$/);
  assert.equal(
    heldCard.querySelector('[title="Wait for the schema review. Then continue with the API."]')
      ?.textContent,
    "Held by planner",
  );
  assert.doesNotMatch(heldCard.textContent ?? "", /Then continue|Queued|On hold/);
  const capacityCard = selector("#80, Standalone task")!;
  header(capacityCard, "Waiting for capacity", "4m ago");
  assert.doesNotMatch(capacityCard.textContent ?? "", /Queued|work slot/);
  assert.ok(selector("Queue controls menu"), "the shared pause split button renders");
  assert.ok(text().includes("All projects"), "the shared project filter renders");
  const mergeHoldReason = "Verify the release evidence";
  held = {
    ...held,
    phase: "merging",
    lifecycle: {
      ...task("held-task", "merging").lifecycle,
      admittedAtMs: held.lifecycle.admittedAtMs,
    },
    wait: "merge_hold",
    hold: { reason: mergeHoldReason },
    stateLabel: "Merge held by planner",
  };
  taskPhase = "working";
  const beforeTransition = routes.map(count);
  emit("invalidate", { taskId: "board-task", version: 9 });
  await click("Merging, 1");
  const mergeStatus = selector("#81, Held task")?.querySelector(`[title="${mergeHoldReason}"]`);
  assert.equal(mergeStatus?.textContent, "Merge held by planner");
  await click("Working, 1");
  await eventually(() => Boolean(selector("#80, Standalone task")), "working view renders");
  const workingCard = selector("#80, Standalone task")!;
  const workingHeader = header(workingCard, "Working*", "12m ago");
  const title = [...workingCard.querySelectorAll("div")].find(
    (node) => node.childElementCount === 0 && node.textContent === "Standalone task",
  );
  assert.ok(title);
  const style = (element: Element) => dom.window.getComputedStyle(element);
  assert.equal(style(title).fontWeight, "400");
  // T3's standard sidebar uses text-foreground/75 here, text-foreground on
  // the open row, and text-secondary-label on metadata (nightly 20261124.5191).
  assert.equal(style(title).color, "rgba(245, 245, 245, 0.75)");
  assert.equal(title.getAttribute("title"), "Standalone task");
  assert.equal(style(title).whiteSpace, "nowrap");
  assert.equal(style(title).textOverflow, "ellipsis");
  for (const label of ["#80", "Fixture project", "12m ago"]) {
    const node = [...workingHeader.querySelectorAll("div")].find(
      (item) => item.textContent === label,
    );
    assert.ok(node, label);
    assert.equal(style(node).color, "rgb(129, 129, 129)");
  }
  const statusLine = title.nextElementSibling?.querySelector(
    '[title="Wait before dispatching again."]',
  );
  assert.equal(statusLine?.textContent, "Working*");
  assert.equal(style(statusLine.lastElementChild!).color, "rgb(129, 129, 129)");
  assert.doesNotMatch(workingCard.textContent ?? "", /On hold/);
  assert.deepEqual(
    routes.map(
      (route, i) => count(route) - required(beforeTransition[i], `the count for ${route}`),
    ),
    [1, 0, 0, 0],
  );
  const cardStrip = workingCard.parentElement?.querySelector(
    '[role="img"][aria-label^="Progress:"]',
  );
  assert.ok(cardStrip, "the card has an accessible progress strip");
  assert.ok(
    workingCard.compareDocumentPosition(cardStrip) & dom.window.Node.DOCUMENT_POSITION_FOLLOWING,
    "the strip follows the compact card body",
  );
  assert.ok(
    workingCard.parentElement?.lastElementChild?.contains(cardStrip),
    "the strip is at the bottom of the card",
  );
  assert.equal(cardStrip.children.length, 5, "one bar per code task step");
  assert.equal(cardStrip.textContent, "", "card bars have no visible text");
  assert.match(
    cardStrip.getAttribute("aria-label") ?? "",
    /Working \(current, 13m 51s\).*Review \(todo, Round 2 · 7m\)/,
  );
  const footer = cardStrip.parentElement!;
  const body = workingCard.firstElementChild!;
  const tile = body.firstElementChild!;
  const leftPadding = (element: Element) => Number.parseFloat(style(element).paddingLeft) || 0;
  assert.equal(
    leftPadding(footer),
    leftPadding(workingCard) +
      Number.parseFloat(style(tile).width) +
      Number.parseFloat(style(body).gap),
  );
  assert.equal(
    Number.parseFloat(style(footer).paddingRight) || 0,
    Number.parseFloat(style(workingCard).paddingRight) || 0,
  );
  for (const segment of cardStrip.children)
    assert.equal(style(segment.firstElementChild!).height, "2px");

  const tooltip = () => dom.window.document.querySelector('[role="tooltip"]');
  for (const [index, text] of [
    [1, "Working · 13m 51s"],
    [2, "Review · Round 2 · 7m"],
    [3, "Merge · not started"],
  ] as const) {
    const segment = required(cardStrip.children[index], `the segment at ${index}`);
    segment.dispatchEvent(new dom.window.PointerEvent("pointerenter", { pointerType: "mouse" }));
    await eventually(() => tooltip()?.textContent === text, "hover shows " + text);
    segment.dispatchEvent(new dom.window.PointerEvent("pointerleave", { pointerType: "mouse" }));
    await eventually(() => !tooltip(), "leaving the segment dismisses the tooltip");
  }

  await click("#80, Standalone task");
  const detailStep = (name: string) =>
    selector("Task detail")?.querySelector(`[aria-label^="Step ${name}:"]`);
  await eventually(
    () => Boolean(detailStep("Working")?.textContent?.includes("13m 51s")),
    "the selected task displays its run duration in the timeline",
  );
  assert.equal(style(title).fontWeight, "400");
  assert.equal(style(title).color, "rgb(245, 245, 245)");
  const taskHeading = selector("Task detail")?.querySelector('[role="heading"]');
  assert.equal(taskHeading?.textContent, "Standalone task");
  assert.notEqual(style(taskHeading).whiteSpace, "nowrap");
  assert.match(selector("Task detail")?.textContent ?? "", /board-fixture#80/);
  assert.match(selector("Task detail")?.textContent ?? "", /Wait before dispatching again\./);
  assert.match(detailStep("Review")?.textContent ?? "", /Review.*Round 2/);
  // The first bar of each detail step: step > bar row > segment > bar.
  const detailColours = ["Queued", "Working", "Review", "Merge", "Close"].map(
    (name) =>
      dom.window.getComputedStyle(
        detailStep(name)!.firstElementChild!.firstElementChild!.firstElementChild!,
      ).backgroundColor,
  );
  const colours = (strip: Element) =>
    Array.from(strip.children, (step) => {
      assert.ok(step.firstElementChild);
      return dom.window.getComputedStyle(step.firstElementChild).backgroundColor;
    });
  assert.equal(
    new Set(colours(cardStrip)).size,
    3,
    "done, current and future bars have different colours",
  );
  const cardColours = colours(cardStrip);
  for (const index of [0, 3, 4])
    assert.equal(
      detailColours[index],
      cardColours[index],
      "card and detail use the same done and future colours",
    );
  const beforeClock = requests.length;
  clock += 2000;
  await eventually(() => text().includes("13m 53s"), "run duration ticks locally");
  assert.equal(requests.length, beforeClock);

  const beforeDetail = routes.map(count);
  const detailReads = count("/tasks/board-task");
  emit("invalidate", { taskId: "board-task", version: 9, detailOnly: true });
  await eventually(
    () => count("/tasks/board-task") === detailReads + 1,
    "detail changes refresh the open task",
  );
  assert.deepEqual(
    routes.map((route, i) => count(route) - required(beforeDetail[i], `the count for ${route}`)),
    [0, 0, 0, 0],
  );
  workerRunning = true;
  emit("invalidate", { taskId: "board-task", version: 10 });
  await eventually(
    () =>
      Boolean(selector("#80, Standalone task")?.textContent?.endsWith("Standalone taskWorking")),
    "the task list shows the running worker",
  );
  const beforePause = taskReads();
  dispatch = { ...dispatch, mode: "paused" };
  emit("settings");
  await eventually(
    () => Boolean(selector("Draining · 1 active")),
    "the paused header keeps the live worker count",
  );
  assert.equal(taskReads(), beforePause, "pausing reuses the loaded task list");
  dispatch = { ...dispatch, mode: "running" };
  emit("settings");
  await eventually(() => !selector("Draining · 1 active"), "resuming clears the draining pill");

  const beforeLeads = planningReads().length;
  await click("Leads, 4");
  await eventually(
    () => Boolean(selector(`Lead: ${longLead}, Status: Open`)),
    "the Leads view uses the loaded items",
  );
  assert.equal(planningReads().length, beforeLeads, "opening Leads makes no collection reads");
  const triageTitles = (view: string, kind: string) => {
    const list = selector(view + " list");
    assert.ok(list);
    return [...list.querySelectorAll(`[role="button"][aria-label^="${kind}: "]`)].map((card) =>
      card.querySelector("[title]")?.getAttribute("title"),
    );
  };
  const expectParked = (kind: string, title: string, openLabel: string) => {
    const parked = selector(`${kind}: ${title}, Status: Parked · ${parkReason}`);
    const open = selector(openLabel);
    assert.ok(parked && open);
    const body = parked.firstElementChild!;
    assert.equal(style(body).filter, "grayscale(1)");
    assert.equal(style(body).opacity, "0.75");
    assert.notEqual(style(open.firstElementChild!).filter, "grayscale(1)");
    assert.equal(parked.querySelector(`[title="${parkReason}"]`)?.textContent, "Parked");
    assert.doesNotMatch(parked.textContent ?? "", /Paused until/);
  };
  const filterState = async (name: string, from: string, to: string) => {
    await click(`Filter ${name} by state, ${from}`);
    await click(`Filter ${name} by state: ${to}`);
  };
  const expectLeadBadge = (title: string, badgeTitle: string) => {
    const card = selector(`Lead: ${title}, Status: Open`);
    assert.ok(card, title);
    const badge = generatedProjectBadge(badgeTitle);
    const mark = [...card.querySelectorAll("div")].find(
      (node) => node.textContent === badge.monogram,
    );
    assert.ok(mark, `badge for ${badgeTitle}`);
    assert.equal(style(mark).color, projectBadgeWebStyle(badge, true).color);
    const text = card.querySelector(`[title="${title}"]`);
    assert.ok(text, "full native title");
    assert.equal(style(text).whiteSpace, "nowrap");
    assert.equal(style(text).textOverflow, "ellipsis");
    header(card, "Open", "36m ago");
    assert.equal(
      card.querySelector('[title="awaiting a check"]'),
      null,
      "an open lead carries no check hint",
    );
  };
  expectLeadBadge(longLead, "Fixture project");
  expectLeadBadge("Lead with a saved T3 title", boundTitle);
  expectLeadBadge("Lead spanning mixed bindings", "Fixture project");
  const leadOrder = triageTitles("Leads", "Lead");
  assert.deepEqual(leadOrder.slice(0, 3), [longLead, parkedLead, "Lead with a saved T3 title"]);
  expectParked("Lead", parkedLead, `Lead: ${longLead}, Status: Open`);
  const beforeFilters = planningReads().length;
  await filterState("leads", "All", "Open");
  await eventually(
    () => !triageTitles("Leads", "Lead").includes(parkedLead),
    "open leads exclude parked",
  );
  assert.deepEqual(
    triageTitles("Leads", "Lead"),
    leadOrder.filter((name) => name !== parkedLead),
  );
  await filterState("leads", "Open", "Parked");
  await eventually(() => triageTitles("Leads", "Lead").length === 1, "parked leads filter settles");
  assert.deepEqual(triageTitles("Leads", "Lead"), [parkedLead]);
  await filterState("leads", "Parked", "All");
  await eventually(
    () => triageTitles("Leads", "Lead").length === leadOrder.length,
    "all leads restored",
  );
  assert.equal(planningReads().length, beforeFilters, "state filters do not read the API");
  await click(`Lead: ${parkedLead}, Status: Parked · ${parkReason}`);
  await eventually(
    () => selector("Parked")?.textContent?.includes(parkReason) ?? false,
    "the parked lead detail shows the reason",
  );
  await click(`Lead: ${longLead}, Status: Open`);
  await eventually(
    () => selector("Lead detail")?.querySelector('[role="heading"]')?.textContent === longLead,
    "the entire lead title is shown in detail",
  );
  const leadHeading = selector("Lead detail")!.querySelector('[role="heading"]')!;
  assert.notEqual(style(leadHeading).whiteSpace, "nowrap");
  assert.equal(style(leadHeading).getPropertyValue("-webkit-line-clamp"), "");
  await click("Papercuts, 3");
  await eventually(() => triageTitles("Papercuts", "Papercut").length === 3, "all papercuts shown");
  assert.deepEqual(triageTitles("Papercuts", "Papercut"), [papercut, parkedCut, secondCut]);
  expectParked("Papercut", parkedCut, `Papercut: ${papercut}, Status: Open`);
  await filterState("papercuts", "All", "Parked");
  await eventually(
    () => triageTitles("Papercuts", "Papercut").length === 1,
    "parked papercuts filter settles",
  );
  assert.deepEqual(triageTitles("Papercuts", "Papercut"), [parkedCut]);
  await filterState("papercuts", "Parked", "Open");
  await eventually(
    () => triageTitles("Papercuts", "Papercut").length === 2,
    "open papercuts filter settles",
  );
  assert.deepEqual(triageTitles("Papercuts", "Papercut"), [papercut, secondCut]);
  const cutCard = selector(`Papercut: ${papercut}, Status: Open`);
  assert.ok(cutCard);
  header(cutCard, "Open", "4h ago");
  const cutTitle = cutCard.querySelector(`[title="${papercut}"]`);
  assert.ok(cutTitle);
  assert.equal(style(cutTitle).textOverflow, "ellipsis");
  await click(`Papercut: ${secondCut}, Status: Open`);
  await click("Edit papercut");
  const editField = (label: string, value: string) => {
    const field = selector(label) as HTMLInputElement | HTMLTextAreaElement;
    const prototype =
      field instanceof dom.window.HTMLTextAreaElement
        ? dom.window.HTMLTextAreaElement.prototype
        : dom.window.HTMLInputElement.prototype;
    Object.getOwnPropertyDescriptor(prototype, "value")!.set!.call(field, value);
    field.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
    return field;
  };
  const editedTitle = "Revised papercut";
  const editedBody = "    first line is an indented code block\n";
  assert.ok(!selector("Impact"), "the Rust editor has title and Markdown body fields");
  editField("Title", editedTitle);
  editField("Body", editedBody);
  await click("Save changes");
  await eventually(
    () => !selector("Body") && editableCut.version === 12,
    "saves at the opened Rust item version",
  );
  assert.deepEqual(papercutWrites, [
    {
      path: "/api/engine/planning/fixture/items/second-cut",
      body: {
        version: 11,
        title: editedTitle,
        body: editedBody,
        lanes: ["delivery"],
      },
    },
  ]);
  await eventually(
    () => Boolean(selector(`Papercut: ${editedTitle}, Status: Open`)),
    "list shows the saved title",
  );
  await click("Edit papercut");
  const draft = "Keep my draft after a conflict";
  const draftField = editField("Body", draft);
  editableCut = {
    ...editableCut,
    title: "Concurrent papercut title",
    version: 13,
  };
  emit("planning");
  await eventually(
    () => Boolean(selector("Papercut detail")?.textContent?.includes(editableCut.title)),
    "detail refreshes during editing",
  );
  await click("Save changes");
  await eventually(
    () => text().includes("This papercut changed since you opened the editor."),
    "the engine refuses the version that opened the form",
  );
  assert.equal(draftField.value, draft);
  assert.equal(editableCut.title, "Concurrent papercut title", "the refused draft changed nothing");
  assert.equal(
    papercutWrites.at(-1)?.body.version,
    12,
    "the save carried the version the form opened at",
  );
  await click("Working, 1");

  // Dispatch hold writes the Rust Dispatch mode through Settings.
  dispatch = { ...dispatch, usage: "high", usageUntilMs: clock + 500 };
  await click("Queue controls menu");
  await click("Dispatch hold");
  await eventually(() => writes.length === 1, "the hold is written to the Dispatch domain");
  const write = required(writes[0], "the dispatch hold write");
  assert.equal(write.path, "/api/engine/settings/dispatch");
  assert.equal(write.body.value.mode, "held");

  // A Stop that persists and notifies before returning 503 still refreshes
  // the board truthfully without touching Storage (#1753 isolation).
  const storageBeforeFailedStop = count("/settings/storage");
  const dispatchBeforeFailedStop = count("/settings/dispatch");
  dispatchSaveError = "database unavailable during stop delivery";
  await click("Queue controls menu");
  await click("Stop");
  await eventually(
    () => text().includes("database unavailable during stop delivery"),
    "the board presents the Dispatch Stop error truthfully",
  );
  await eventually(
    () => Boolean(selector("Draining · 1 active")),
    "the settings wake updates the board to the persisted Stopped mode",
  );
  assert.ok(count("/settings/dispatch") > dispatchBeforeFailedStop, "fresh Dispatch readback ran");
  assert.equal(
    count("/settings/storage"),
    storageBeforeFailedStop,
    "Dispatch wake adds no Storage read (#1753)",
  );
  dispatch = { ...dispatch, mode: "held" };
  dispatchVersion += 1;
  emit("settings");
  await eventually(
    () => Boolean(selector("Dispatch held")),
    "board restores held state before Settings",
  );

  const beforeSettings = planningReads().length;
  await click("Settings");
  assert.equal(dom.window.location.pathname, "/settings");
  await eventually(() => text().includes("Usage level"), "the shared Limits section renders");
  assert.ok(selector("Usage level slider, High"));
  const dispatchReadsBeforeExpiry = count("/settings/dispatch");
  clock += 500;
  await eventually(
    () => text().includes("Normal in force"),
    "the built dark board refreshes at expiry",
  );
  assert.ok(count("/settings/dispatch") > dispatchReadsBeforeExpiry);
  assert.equal(count("/settings/storage"), 1, "expiry adds no Storage read");

  // In Settings -> Dispatch limits, an uncertain save that persists and notifies
  // before returning 503 shows the error truthfully and reads back the saved value
  // from Dispatch only (never Storage).
  const storageBeforeUncertain = count("/settings/storage");
  const dispatchBeforeUncertain = count("/settings/dispatch");
  const profilesBeforeUncertain = count("/settings/profiles");
  dispatchSaveError = "could not confirm dispatch settings save";
  await click("Increase Per project dispatch limit (slots, 1–32)");
  await eventually(
    () => text().includes("could not confirm dispatch settings save"),
    "Limits presents the unconfirmed save error truthfully",
  );
  await eventually(
    () =>
      (selector("Per project dispatch limit (slots, 1–32)") as HTMLInputElement | null)?.value ===
      "3",
    "Limits reads back the persisted Dispatch value",
  );
  assert.ok(
    count("/settings/dispatch") > dispatchBeforeUncertain,
    "domain-only Dispatch readback ran",
  );
  assert.equal(
    count("/settings/storage"),
    storageBeforeUncertain,
    "Dispatch save error adds no Storage read (#1753)",
  );
  assert.ok(count("/settings/profiles") >= profilesBeforeUncertain);
  const settings = selector("Standalone Nucleus settings");
  const back = selector("Back to board");
  assert.ok(settings && back);
  assert.equal(back.getAttribute("role"), "button");
  assert.equal(back.tabIndex, 0);
  assert.equal(style(settings).paddingLeft, "24px");
  hostThemeAvailable = false;
  emit("theme");
  await eventually(
    () => style(back).backgroundColor === "rgb(37, 41, 50)",
    "Settings uses the dark system palette when the host has no theme",
  );
  systemTheme.matches = false;
  systemTheme.dispatchEvent(new dom.window.Event("change"));
  await eventually(
    () => style(back).backgroundColor === "rgb(231, 235, 240)",
    "open Settings follows a system appearance change",
  );
  hostThemeAvailable = true;
  emit("theme");
  assert.doesNotMatch(text(), /Concurrent host calls|Advanced limits/);
  assert.ok(!text().includes("Telemetry"), "retired sections stay hidden");
  await click("Storage");
  await eventually(
    () => Boolean(selector("Placement, Internal")),
    "Storage shows Internal placement",
  );
  const pathField = (label: string) => {
    const inputs = dom.window.document.querySelectorAll<HTMLInputElement>(
      `input[aria-label="${label}"]`,
    );
    assert.equal(inputs.length, 1, label + " has one path control");
    return required(inputs[0], label + " has one path control");
  };
  assert.match(selector("Placement in force")!.textContent, /^In force: Internal ·/);
  assert.match(text(), /Database backups: 1 verified/);
  assert.match(text(), /Configuration backups: 1 verified.*1 could not be verified/);
  assert.equal(selector("Retired locations"), null);
  assert.equal(pathField("Worktrees").placeholder, "/e/work");
  assert.equal(pathField("Build output").placeholder, "/e/builds");
  await eventually(
    () => pathField("Run scratch").value === scratchOverride,
    "the saved scratch override is restored",
  );
  assert.ok(!selector("Storage help text"), "the explanation opens from the help control");
  await click("Storage help");
  const storageHelp = () => selector("Storage help text")?.textContent ?? "";
  await eventually(
    () => storageHelp().includes("With Barge, each default comes from its storage class."),
    "Storage help opens in the bundle",
  );
  assert.match(storageHelp(), /defaults for worktrees, scratch and build output/);
  assert.match(storageHelp(), /Internal uses the platform defaults/);
  assert.match(storageHelp(), /absolute path to override a default/);
  assert.match(storageHelp(), /clears individual path overrides and keeps Worktrees/);
  await click("Storage help");
  await click("Placement, Internal");
  await click("Placement: Barge");
  await eventually(
    () => Boolean(selector("Placement, Barge")),
    "Storage shows the saved Barge placement",
  );
  assert.match(selector("Placement in force")!.textContent, /^In force: Internal ·/);
  const storageWrite = writes.find(({ path }) => path.endsWith("/settings/storage"));
  assert.equal(storageWrite?.body.value.placement, "barge");
  assert.equal(storageWrite?.body.value.scratchRoot, scratchOverride);
  activePlacement = "barge";
  emit("storage");
  await eventually(
    () => selector("Placement in force")?.textContent?.startsWith("In force: Barge ·") === true,
    "the board refreshes the active placement",
  );
  assert.equal(pathField("Worktrees").placeholder, "/pool/worktrees/nucleus");
  assert.equal(pathField("Build output").placeholder, "/pool/builds/nucleus");
  assert.equal(pathField("Run scratch").placeholder, scratchOverride);
  assert.equal(pathField("Run scratch").value, scratchOverride);
  t.diagnostic(
    "Storage help covered Internal defaults, saved and active Barge placement, and the retained scratch override.",
  );

  assert.equal(githubCalls.length, 0, "GitHub account status is read only when its settings open");
  await click("GitHub");
  await eventually(
    () => Boolean(selector("Reviewer, Installed gh")),
    "the default reviewer uses Installed gh",
  );
  assert.match(text(), /GitHub sign-in is unavailable/);
  assert.equal(selector("Sign in"), null);
  await click("Reviewer help");
  await eventually(
    () =>
      selector("Reviewer help text")?.textContent?.includes(
        "where the Nucleus Agents GitHub App is installed",
      ) === true,
    "reviewer help explains the account and app-installation access requirement",
  );
  await click("Reviewer help");

  const refreshGitHub = async () => {
    await click("Storage");
    await click("GitHub");
  };
  githubSettings = { ...githubSettings, canSignIn: true };
  await refreshGitHub();
  await click("Sign in");
  await eventually(
    () => text().includes("Starting GitHub sign-in"),
    "sign-in shows progress before the code arrives",
  );
  githubFlow = "waiting";
  await eventually(
    () => selector("GitHub device code")?.textContent === "ABCD-EFGH",
    "the device code arrives",
  );
  const verificationLink = dom.window.document.querySelector<HTMLAnchorElement>(
    'a[href="https://github.com/login/device"]',
  );
  assert.equal(verificationLink?.textContent, "https://github.com/login/device");
  assert.equal(verificationLink?.target, "_blank");
  assert.equal(verificationLink?.rel, "noreferrer");
  assert.match(
    text(),
    /Waiting for GitHub authorization/,
    "device-code progress works without a TTL",
  );
  await click("Cancel");
  await eventually(
    () => !selector("GitHub device code") && Boolean(selector("Sign in")),
    "cancellation clears the code",
  );
  assert.equal(githubCalls.filter(({ method }) => method === "DELETE").length, 1);
  assert.equal(githubSettings.reviewerAccountId, null);

  await click("Sign in");
  await eventually(() => githubFlowCount === 2, "the second sign-in starts");
  githubFlow = "failed";
  await eventually(
    () => text().includes("GitHub sign-in expired."),
    "expired sign-in is actionable",
  );
  assert.equal(selector("GitHub device code"), null);
  await click("Dismiss");

  await click("Sign in");
  await eventually(() => githubFlowCount === 3, "the third sign-in starts");
  githubFlow = "confirm";
  await eventually(
    () => text().includes("Use @fixture-reviewer for reviews?"),
    "confirmation names the verified account",
  );
  assert.equal(githubSettings.reviewerAccountId, null, "sign-in does not select until confirmed");
  await click("Use account");
  await eventually(
    () => Boolean(selector("Reviewer, @fixture-reviewer, Saved sign-in")),
    "confirmed reviewer is connected",
  );
  assert.equal(githubSettings.reviewerAccountId, reviewerId);
  await click("Reviewer, @fixture-reviewer, Saved sign-in");
  await click("Reviewer: Installed gh");
  await eventually(
    () => Boolean(selector("Reviewer, Installed gh")),
    "Installed gh unlinks reviewer selection",
  );
  assert.equal(githubSettings.accounts.length, 1, "unlink keeps the saved account");

  githubSettings = {
    ...githubSettings,
    accounts: [{ ...reviewer, presence: "missing" }],
  };
  await refreshGitHub();
  await click("Reviewer, Installed gh");
  await click("Reviewer: @fixture-reviewer, Sign-in required");
  await eventually(
    () => Boolean(selector("Reconnect")),
    "missing credentials offer reconnect for the selected reviewer",
  );
  await click("Reconnect");
  await eventually(() => githubFlowCount === 4, "reconnect starts a new sign-in");
  await click("Cancel");
  await eventually(() => Boolean(selector("Reconnect")), "cancel returns to accounts");

  githubSettings = {
    ...githubSettings,
    accounts: [{ ...reviewer, presence: "unavailable" }],
  };
  emit("settings");
  await eventually(
    () => Boolean(selector("Reviewer, @fixture-reviewer, Account storage unavailable")),
    "a settings push refreshes credential status and preserves the selected reviewer",
  );
  assert.ok(selector("Reconnect"), "unavailable credentials offer an explicit reconnect");
  assert.equal(
    selector("Reviewer, Installed gh"),
    null,
    "unavailable credentials never select Installed gh",
  );

  await click("Reconnect");
  await eventually(() => githubFlowCount === 5, "reconnect starts another sign-in");
  githubFlow = "confirm";
  await eventually(
    () => text().includes("Use @fixture-reviewer for reviews?"),
    "reconnect shows the verified login before saving",
  );
  await click("Use account");
  await eventually(
    () => Boolean(selector("Reviewer, @fixture-reviewer, Saved sign-in")),
    "confirmed sign-in reconnects the reviewer",
  );
  assert.ok(
    githubCalls.every(({ body }) => !JSON.stringify(body)?.includes("fixture-unexpected-secret")),
  );

  invalidGitHubResponse = true;
  await refreshGitHub();
  await eventually(
    () => text().includes("The task engine returned an invalid response."),
    "the browser rejects a response outside the public shape",
  );
  assert.ok(!text().includes("fixture-unexpected-secret"));
  assert.equal(selector("Reviewer, @fixture-reviewer, Saved sign-in"), null);
  invalidGitHubResponse = false;
  await click("Retry GitHub accounts");
  await eventually(
    () => Boolean(selector("Reviewer, @fixture-reviewer, Saved sign-in")),
    "the public response restores Settings",
  );
  const githubReads = () =>
    githubCalls.filter(({ method, route }) => method === "GET" && route === "").length;
  const priorReads = githubReads();
  githubSettings = { ...githubSettings, workerAccountId: reviewerId };
  await refreshGitHub();
  await eventually(
    () =>
      githubReads() > priorReads &&
      Boolean(selector("Reviewer, @fixture-reviewer, Saved sign-in")) &&
      !selector("Sign out"),
    "an account still selected by the worker cannot be signed out",
  );
  githubSettings = { ...githubSettings, workerAccountId: null };
  await refreshGitHub();
  await click("Sign out");
  await eventually(
    () => text().includes("Sign out of @fixture-reviewer and use Installed gh for reviews?"),
    "sign-out confirms the named account",
  );
  assert.ok(!githubCalls.some(({ route }) => route.endsWith("/sign-out")));
  assert.equal(githubSettings.reviewerAccountId, reviewerId);
  let finishSignOut: () => void = () => {};
  githubSignOutGate = new Promise<void>((resolve) => {
    finishSignOut = resolve;
  });
  await click("Sign out");
  await eventually(
    () => githubCalls.some(({ route }) => route.endsWith("/sign-out")),
    "confirmed sign-out calls the engine",
  );
  assert.ok(
    selector("Reviewer, @fixture-reviewer, Saved sign-in"),
    "a pending sign-out keeps the selected reviewer",
  );
  assert.equal(selector("Reviewer, Installed gh"), null, "the UI waits for confirmed sign-out");
  finishSignOut();
  await eventually(
    () => Boolean(selector("Reviewer, Installed gh")),
    "sign-out clears the reviewer selection",
  );
  assert.equal(githubSettings.accounts.length, 0);
  t.diagnostic(
    "GitHub Settings covered default and configured reviewers, device sign-in, cancel, expiry, reconnect, explicit sign-out and public fields.",
  );

  await click("MCP Tokens");
  await eventually(
    () => selector("MCP endpoint URL")?.textContent === "http://127.0.0.1:4319/mcp",
    "MCP Tokens shows the loopback Streamable HTTP URL",
  );
  const tokenNameInput = dom.window.document.querySelector<HTMLInputElement>(
    'input[aria-label="Token name"]',
  );
  assert.ok(tokenNameInput);
  const inputSetter = Object.getOwnPropertyDescriptor(
    dom.window.HTMLInputElement.prototype,
    "value",
  )?.set;
  inputSetter?.call(tokenNameInput, "gemini-desktop");
  tokenNameInput.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
  await eventually(
    () => selector("Create token")?.getAttribute("aria-disabled") !== "true",
    "Create token enables for non-empty name",
  );
  await click("Create token");
  await eventually(
    () => selector("Plaintext MCP token")?.textContent === `nmcp_${"b".repeat(64)}`,
    "MCP Tokens reveals the newly created plaintext token once",
  );
  await eventually(
    () => Boolean(selector("Revoke gemini-desktop")),
    "active token appears with Revoke control",
  );
  await click("Revoke gemini-desktop");
  await eventually(
    () => !selector("Revoke gemini-desktop") && text().includes("Revoked"),
    "revoking an MCP token updates the built board immediately",
  );

  await click("Profiles");
  await eventually(
    () => Boolean(selector("Fixture worker, all roles: 49 of 49 recent assignments")),
    "profile usage renders",
  );
  const toggle = selector("Disable Fixture worker");
  assert.ok(toggle && toggle.getAttribute("aria-disabled") !== "true");
  await click("Edit Fixture worker");
  const editor = selector("Fixture worker editor");
  assert.ok(editor);
  assert.ok(editor.querySelector('[aria-label="Profile dispatch row"]'));
  assert.equal(selector("Choose which project to use"), null);
  await click("Model, Luna, gpt-6-luna");
  await click("Model: Sol, gpt-6.1-sol");
  await eventually(
    () => fixtureModel === "gpt-6.1-sol",
    "the model selection saves through the Rust settings shape",
  );
  assert.ok(selector("Model, Sol, gpt-6.1-sol"));
  assert.doesNotMatch(editor.textContent ?? "", /\b(?:Roles?|Scopes?|Coordinator)\b/i);
  assert.equal(editor.querySelector('[role="switch"], [role="checkbox"]'), null);
  await click("Close Fixture worker");
  assert.ok(text().includes("Unavailable"), "the subscription pause renders");
  assert.doesNotMatch(text(), /Reading subscriptions/);
  await click("Reset fixture team");
  await eventually(
    () => pausedGroups.length === 0 && !selector("Reset fixture team"),
    "manual subscription reset renders",
  );
  const beforeUsage = routes.map(count);
  usageCount = 50;
  resetAt = now + 60_000;
  emit("profile-usage");
  await eventually(
    () => text().includes("Unavailable until"),
    "runtime subscription pause renders",
  );
  assert.ok(selector("Fixture worker, all roles: 50 of 50 recent assignments"));
  assert.deepEqual(
    routes.map((route, i) => count(route) - required(beforeUsage[i], `the count for ${route}`)),
    [0, 1, 0, 0],
  );

  const beforeReconnect = routes.map(count);
  assert.ok(closeStream);
  closeStream();
  await eventually(
    () =>
      count("/events") === 2 &&
      count("/profiles/usage") > required(beforeReconnect[1], "the profiles usage count"),
    "a reconnected stream refreshes visible Settings",
  );
  // Storage is read once: by the open Settings screen's own query, not the shared settings read.
  assert.deepEqual(
    routes.map((route, i) => count(route) - required(beforeReconnect[i], `the count for ${route}`)),
    [0, 1, 1, 1],
  );
  assert.equal(
    planningReads().length,
    beforeSettings,
    "operator Settings makes no planning requests, including on reconnect",
  );

  await click("Back to board");
  // Advance the record polling interval in the browser without disturbing
  // reconnect timers or the rendering clock.
  const setInterval = dom.window.setInterval.bind(dom.window);
  const clearInterval = dom.window.clearInterval.bind(dom.window);
  const recordTimers = new Map<number, { next: number; run: () => void }>();
  let intervalId = 0;
  let intervalClock = 0;
  t.mock.method(dom.window, "setInterval", (run: () => void, delay?: number) => {
    if (delay !== 4000) return setInterval(run, delay);
    const id = --intervalId;
    recordTimers.set(id, { next: intervalClock + delay, run });
    return id;
  });
  t.mock.method(dom.window, "clearInterval", (id: number) => {
    if (id < 0) recordTimers.delete(id);
    else clearInterval(id);
  });
  const advanceRecordClock = async () => {
    intervalClock += 4100;
    for (const timer of recordTimers.values()) {
      if (timer.next > intervalClock) continue;
      timer.next += 4000;
      timer.run();
    }
    await new Promise<void>((resolve) => dom.window.requestAnimationFrame(() => resolve()));
  };

  decisionOpen = true;
  decisionTaskLinked = true;
  emit("decisions");
  await eventually(() => Boolean(selector("Needs you, 1")), "the decision is back on the board");
  const decisionCard = () =>
    dom.window.document.querySelector<HTMLElement>(
      '[aria-label^="Decision: Which route should we take?"]',
    );
  const itemRoute = "/planning/fixture/items";
  const decisionRoute = "/planning/fixture/decisions";
  const records = [
    {
      detail: "Lead detail",
      view: "Leads, 4",
      event: "planning",
      route: itemRoute,
      card: () => selector(`Lead: ${longLead}, Status: Open`),
    },
    {
      detail: "Papercut detail",
      view: "Papercuts, 3",
      event: "planning",
      route: itemRoute,
      card: () => selector(`Papercut: ${papercut}, Status: Open`),
    },
    {
      detail: "Decision detail",
      view: "Needs you, 1",
      event: "decisions",
      route: decisionRoute,
      card: decisionCard,
    },
  ];
  for (const { detail, view, event, route, card } of records) {
    await click(view);
    await eventually(() => Boolean(card()), detail + " card is available");
    const beforeOpen = count(route);
    card()!.click();
    const current = event === "planning" ? itemBody : decisionQuestion;
    await eventually(
      () => selector(detail)?.textContent?.includes(current) === true,
      detail + " initial read",
    );
    assert.equal(count(route) - beforeOpen, 1, detail + " reads once on opening");
    if (detail === "Lead detail") {
      assert.doesNotMatch(selector(detail)!.textContent, /Check brief|Not checked|Not approved/);
      assert.equal(selector("Approve the checked version"), null);
    }
    if (detail === "Decision detail") {
      assert.equal(selector("Withdraw reason"), null);
      await click("Open linked task board-fixture#80 · Standalone task · Fixture project");
      await eventually(
        () => selector("Task detail")?.textContent?.includes("Standalone task") === true,
        "the linked task opens",
      );
      card()!.click();
      await eventually(() => Boolean(selector("Decision detail")), "the decision reopens");
    }

    const collectionRoute = event === "decisions" ? route + "?pending=true" : route;
    const beforeIdle = count(route);
    const beforeList = count(collectionRoute);
    await advanceRecordClock();
    assert.equal(
      count(route) - beforeIdle,
      0,
      detail + " has no interval reads on a healthy stream",
    );

    const changed = detail + " from a push";
    if (event === "planning") itemBody = changed;
    else decisionQuestion = changed;
    emit(event);
    await eventually(
      () => selector(detail)?.textContent?.includes(changed) === true,
      detail + " refreshes on its event",
    );
    assert.equal(
      count(route) - beforeIdle,
      route === collectionRoute ? 2 : 1,
      detail + " refreshes on the event",
    );
    if (route !== collectionRoute) assert.equal(count(collectionRoute) - beforeList, 1);
  }

  let resumeEvents!: () => void;
  reconnectGate = new Promise<void>((resolve) => {
    resumeEvents = resolve;
  });
  t.after(() => resumeEvents());
  closeStream();
  const channel = (state: string) =>
    dom.window.document.querySelector(`[data-live-channel="${state}"]`);
  await eventually(
    () => Boolean(channel("disconnected")) && recordTimers.size === 1,
    "the open decision starts its fallback read interval when the stream drops",
  );
  const beforeFallback = count(decisionRoute);
  decisionQuestion = "Decision detail during disconnection";
  await advanceRecordClock();
  await eventually(
    () => selector("Decision detail")?.textContent?.includes(decisionQuestion) === true,
    "the open decision refreshes during disconnection",
  );
  assert.equal(count(decisionRoute) - beforeFallback, 1);

  const beforeRecovery = count(decisionRoute);
  const beforeListRecovery = count(decisionRoute + "?pending=true");
  decisionQuestion = "Decision detail after reconnect";
  resumeEvents();
  reconnectGate = undefined;
  await eventually(
    () =>
      Boolean(channel("connected")) &&
      recordTimers.size === 0 &&
      selector("Decision detail")?.textContent?.includes(decisionQuestion) === true,
    "stream reconnection refreshes the open decision and stops its fallback timer",
  );
  assert.equal(count(decisionRoute) - beforeRecovery, 1);
  assert.equal(count(decisionRoute + "?pending=true") - beforeListRecovery, 1);

  const afterRecovery = count(decisionRoute);
  await advanceRecordClock();
  assert.equal(count(decisionRoute) - afterRecovery, 0, "reconnection stops the fallback interval");
  await click("Use option: Same label (first)");
  assert.equal(answeredOption, null, "selecting a choice waits for confirmation");
  await click("Use option: Same label (second)");
  assert.ok(selector("Use option: Third") && selector("Use option: Fourth"));
  await click("Answer");
  await eventually(() => answeredOption === "second", "the board posts the second duplicate's ID");
  await click("Working, 1");
  decisionOpen = false;
  emit("decisions");
  fixtureOrigin = "Example/Board-Fixture";
  emit("settings");
  await click("Projects, All projects");
  const projectRow = () =>
    selector("Project selector")?.querySelector<HTMLElement>(
      '[role="checkbox"][aria-label^="Project Fixture project,"]',
    );
  await eventually(() => Boolean(projectRow()), "the picker shows the active project");
  const picker = selector("Project selector")!.parentElement!;
  const project = projectRow()!;
  const frame = project.parentElement!.parentElement!;
  const name = [...project.querySelectorAll("*")].find(
    (node) => node.childElementCount === 0 && node.textContent === "Fixture project",
  );
  assert.ok(name);
  const activeName = "rgb(245, 245, 245)";
  assert.equal(style(name).color, "rgba(245, 245, 245, 0.75)");
  assert.equal(style(name).fontWeight, "400");
  const popoverFill = style(picker).backgroundColor;
  assert.equal(popoverFill, "rgb(17, 17, 17)");
  assert.equal(style(picker).borderTopColor, "rgba(245, 245, 245, 0.08)");
  const pointer = (element: Element, kind: "pointerenter" | "pointerleave") =>
    element.dispatchEvent(new dom.window.PointerEvent(kind, { pointerType: "mouse" }));
  pointer(project, "pointerenter");
  const hover = "rgba(245, 245, 245, 0.06)";
  await eventually(() => style(frame).backgroundColor === hover, "hover uses the popover tint");
  assert.equal(style(name).color, activeName);
  pointer(project, "pointerleave");
  project.focus();
  await eventually(() => style(frame).backgroundColor === hover, "focus uses the popover tint");
  assert.equal(style(name).color, activeName);
  project.blur();
  project.dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true, shiftKey: true }));
  const selected = "rgba(245, 245, 245, 0.1)";
  await eventually(
    () => style(frame).backgroundColor === selected,
    "the checked row uses a stronger tint",
  );
  assert.equal(style(name).color, activeName);
  assert.ok(
    selector("Working, 1"),
    "the selected project owns its mixed-case repository's working task",
  );
  assert.ok(selector("#80, Standalone task"), "filtering keeps the task visible");
  await click("Clear project selection");
  await click("Project actions for Fixture project");
  const actions = selector("Actions for Fixture project")!;
  const archive = selector("Archive Fixture project")!;
  assert.ok(archive && frame.contains(actions));
  assert.equal(
    style(frame).backgroundColor,
    hover,
    "open row and panel share a single tinted frame",
  );
  assert.equal(style(name).color, activeName);
  assert.equal(style(actions).backgroundColor, "rgba(0, 0, 0, 0)");
  assert.equal(style(archive).backgroundColor, "rgba(0, 0, 0, 0)");
  assert.ok(selector("Remove Fixture project from Nucleus"), "Remove is separate from Archive");
  pointer(archive, "pointerenter");
  await eventually(
    () => style(archive).backgroundColor === hover,
    "action hover adds a tint to the open panel",
  );
  const grey = (color: string) => Number(color.match(/[\d.]+/)?.[0]);
  const blend = (color: string, background: number) => {
    const channels = color.match(/[\d.]+/g)!.map(Number);
    return (
      required(channels[0], "the red channel") * required(channels[3], "the alpha channel") +
      background * (1 - required(channels[3], "the alpha channel"))
    );
  };
  const base = grey(popoverFill);
  const hoverGrey = blend(style(frame).backgroundColor, base);
  const selectedGrey = blend(selected, base);
  const actionGrey = blend(style(archive).backgroundColor, hoverGrey);
  assert.ok(base < hoverGrey && hoverGrey < selectedGrey && selectedGrey < actionGrey);
  const luminance = (channel: number) => ((channel / 255 + 0.055) / 1.055) ** 2.4;
  const actionText = grey(style(archive.lastElementChild!).color);
  assert.ok(
    (luminance(actionText) + 0.05) / (luminance(actionGrey) + 0.05) >= 4.5,
    "action text stays readable over the strongest tint",
  );

  const archiveWrites = () => writes.filter(({ path }) => path === "/api/engine/settings/projects");
  await click("Archive Fixture project");
  await eventually(
    () => projectArchived && !projectRow() && Boolean(selector("Leads, 0")),
    "archive removes the project from the picker and refreshes the menu counts",
  );
  assert.equal(archiveWrites().length, 1);
  assert.ok(selector("Project selector"), "archive leaves the picker open");
  await click("Project settings");
  assert.equal(dom.window.location.pathname, "/settings");
  const { formatLocalDateTime } = await import("../shared/date-time");
  const expectedArchiveTime = formatLocalDateTime(new Date(fixtureArchiveAtMs).toISOString());
  await eventually(
    () =>
      text().includes(`Archived ${expectedArchiveTime} by Operator`) &&
      text().includes("Changed in project settings"),
    "the built board shows current archive actor, reason and time",
  );
  projectArchiveAudit = null;
  emit("settings");
  await eventually(
    () =>
      text().includes("Archived · no audit record") &&
      !text().includes("Changed in project settings"),
    "the built board shows unavailable evidence when the current archive audit is missing",
  );
  await click("Archive audit help");
  await eventually(
    () =>
      selector("Archive audit help text")?.textContent?.includes(
        "The actor, reason, and time of this archive could not be verified.",
      ) === true,
    "the built board opens the missing archive audit explanation",
  );
  await click("Restore Fixture project");
  await eventually(
    () => !projectArchived && Boolean(selector("Archive Fixture project")),
    "Settings restores the project using the same domain write",
  );
  assert.equal(archiveWrites().length, 2);
  await click("Back to board");
  await eventually(() => Boolean(selector("Leads, 4")), "restored project is counted on the board");
  await click("Projects, All projects");
  await eventually(() => Boolean(projectRow()), "the restored project is in the picker");
  await click("Project settings");
  await click("Profiles");
  await eventually(
    () => Boolean(selector("Disable Fixture worker")),
    "operator controls are visible before the session changes",
  );
  const afterProjectSettings = planningReads().length;

  operator = false;
  emit("refresh");
  await eventually(
    () => !selector("Disable Fixture worker"),
    "a new planner session clears operator controls",
  );
  await click("Profiles");
  await eventually(
    () => Boolean(selector("Fixture worker: On")),
    "the scoped planner sees the stored profile",
  );
  assert.equal(selector("Fixture worker: On")?.getAttribute("aria-disabled"), "true");
  assert.equal(selector("GitHub"), null, "a planner session never has the GitHub Settings tab");
  assert.equal(
    selector("MCP Tokens"),
    null,
    "a planner session never has the MCP Tokens Settings tab",
  );
  await eventually(
    () => Boolean(selector("Fixture worker, all roles: 50 of 50 recent assignments")),
    "the planner also sees recorded usage",
  );
  assert.equal(planningReads().length, afterProjectSettings);

  const plannerStream = stream;
  operator = true;
  emit("refresh");
  await eventually(() => stream !== plannerStream, "the operator session resubscribed");
  await click("Profiles");
  await eventually(
    () => Boolean(selector("Disable Fixture worker")),
    "the operator session is restored",
  );
  dispatch = { ...dispatch, usage: "high", usageUntilMs: clock + 500 };
  const dispatchBeforePlanning = count("/settings/dispatch");
  emit("settings");
  await eventually(
    () => count("/settings/dispatch") > dispatchBeforePlanning,
    "the board reads the timed override",
  );
  await click("Back to board");
  const storageBeforePlanning = count("/settings/storage");
  await click("Planning, 1 open lanes");
  await eventually(
    () => text().includes("2 tasks live"),
    "Planning counts both unfinished tasks from the native list",
  );
  clock += 500;
  await wait(600);
  assert.equal(
    count("/settings/storage"),
    storageBeforePlanning,
    "Planning and an off-screen expiry add no Storage reads",
  );
  const beforeOpenLane = requests.length;
  await click("Open lane Delivery");
  await eventually(() => text().includes("Version 1 · edited 2m ago"), "current lane revision age");
  await click("Edit the Delivery document");
  const laneText = selector("Lane document text") as HTMLTextAreaElement;
  const setter = Object.getOwnPropertyDescriptor(
    dom.window.HTMLTextAreaElement.prototype,
    "value",
  )!.set!;
  setter.call(laneText, "# Revised fixture");
  laneText.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
  await click("Save the Delivery document");
  await eventually(() => text().includes("Version 2 · edited just now"), "saved lane revision age");
  await click("Read full document for Delivery");
  await click("Show the earlier version of Delivery");
  await eventually(
    () => text().includes("First planner") && text().includes("First fixture"),
    "history author, time and text",
  );
  assert.match(text(), /Version 1 · First planner · .+ · not the latest/);
  await click("Back to lane Delivery");
  const historyBeforeRefresh = count("/planning/fixture/history/lane/delivery");
  emit("refresh");
  await eventually(
    () => count("/planning/fixture/history/lane/delivery") > historyBeforeRefresh,
    "reload reads revision metadata",
  );
  await eventually(
    () => text().includes("Version 2 · edited just now"),
    "reloaded lane revision age",
  );
  laneHistory.push({
    sequence: 3,
    actor: "importer",
    atMs: clock,
    action: "legacy_version",
    snapshot: {
      key: "delivery",
      version: 2,
      text: laneDocument.document,
      digest: `sha256:${"0".repeat(64)}`,
      author: "Original planner",
      createdAt: "",
    },
  });
  const historyBeforeLegacy = count("/planning/fixture/history/lane/delivery");
  emit("refresh");
  await eventually(
    () =>
      count("/planning/fixture/history/lane/delivery") > historyBeforeLegacy &&
      !text().includes("Version 2 · edited"),
    "legacy revision has no fabricated age",
  );
  assert.doesNotMatch(text(), /NaNd|Invalid Date/);
  await eventually(
    () => selector("Recently finished")?.textContent?.includes("Completed fixture") === true,
    "the terminal cards appear in their lane",
  );
  const flight = selector("In flight")!.textContent;
  assert.match(flight, /1 task/);
  assert.match(flight, /Standalone task/);
  assert.doesNotMatch(flight, /Held task/, "tasks outside this lane stay out of its list");
  const finishedText = () => selector("Recently finished")!.textContent;
  assert.match(finishedText(), /4 in total/);
  assert.match(finishedText(), /Completed PR fixture[^]*PR #79/);
  assert.match(finishedText(), /Completed report fixture[^]*No pull request/);
  assert.match(finishedText(), /Completed fixture[^]*No pull request/);
  assert.match(finishedText(), /Custom PR fixture[^]*https:\/\/example\.invalid\/custom\/change/);
  assert.ok(
    finishedText().indexOf("Completed PR fixture") <
      finishedText().indexOf("Completed report fixture") &&
      finishedText().indexOf("Completed report fixture") <
        finishedText().indexOf("Completed fixture") &&
      finishedText().indexOf("Completed fixture") < finishedText().indexOf("Custom PR fixture"),
    "recently finished outcomes keep descending finishedAt order",
  );
  assert.deepEqual(
    requests.slice(beforeOpenLane).filter((path) => path.startsWith("/api/engine/tasks/")),
    [],
    "lane outcomes do not trigger per-task detail fetches",
  );
  failTaskList = true;
  emit("invalidate", { taskId: "board-task", version: 8 });
  await eventually(
    () => Boolean(selector("Retry loading engine tasks")),
    "a failed refresh is visible in the lane work section",
  );
  assert.ok(selector("In flight")!.contains(selector("Retry loading engine tasks")));
  assert.match(selector("In flight")!.textContent, /Standalone task/);
  failTaskList = false;
  await click("Retry loading engine tasks");
  await eventually(() => !selector("Retry loading engine tasks"), "retry clears the failed read");
  includeCancelledPr = true;
  emit("invalidate", { taskId: "cancelled-pr", version: 8 });
  await eventually(
    () => finishedText().includes("Cancelled PR fixture"),
    "list invalidation refreshes Recently finished with the updated outcome",
  );
  assert.match(finishedText(), /5 in total/);
  assert.match(finishedText(), /Cancelled PR fixture[^]*Cancelled · PR #82/);
  assert.ok(
    finishedText().indexOf("Cancelled PR fixture") < finishedText().indexOf("Completed PR fixture"),
  );
  assert.deepEqual(
    requests.slice(beforeOpenLane).filter((path) => path.startsWith("/api/engine/tasks/")),
    [],
    "invalidated lane outcomes still make no per-task detail fetches",
  );
  await click("Working, 1");
  await click("Projects, All projects");
  await click("Project actions for Fixture project");
  await click("Remove Fixture project from Nucleus");
  await eventually(
    () => Boolean(selector("Remove Fixture project dialog")) && text().includes("No open work"),
    "the shared dialog parsed the native preview",
  );
  const reason = selector("Reason") as HTMLInputElement;
  Object.getOwnPropertyDescriptor(dom.window.HTMLInputElement.prototype, "value")!.set!.call(
    reason,
    "Fixture retired",
  );
  reason.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
  await click("Delete project");
  assert.equal(projectRemoved, false, "a preview and the first click do not delete");
  await click("Delete project Fixture project");
  await eventually(
    () => projectRemoved && !selector("Remove Fixture project dialog"),
    "the board parsed the durable removal receipt and closed the dialog",
  );
  assert.equal(removalWrites, 1);
  if (!selector("Project selector")) await click("Projects, All projects");
  await eventually(
    () => text().includes("No projects yet."),
    "the removed project is absent from the refreshed selector",
  );
  assert.ok(requests.every((path) => path.startsWith("/api/engine/")));
});

void test("an unreadable task list row renders as a partial list while keeping healthy and server-damaged cards visible", async (t) => {
  const wireList = z
    .array(
      z.looseObject({
        identity: z.looseObject({
          id: z.string(),
          reference: z.string(),
          repository: z.string(),
        }),
      }),
    )
    .parse(
      JSON.parse(await readFile(new URL("./fixtures/rust-list.json", import.meta.url), "utf8")),
    );
  const wireBase = required(wireList[0], "the engine /v1/tasks wire fixture");
  const wireIdentity = wireBase.identity;
  const healthyRow = {
    ...wireBase,
    identity: {
      ...wireIdentity,
      id: "healthy-task",
      reference: "roadmap#010",
      repository: "fixture/roadmap",
    },
    number: 10,
    reference: "roadmap#010",
    title: "Healthy queued task",
  };
  // Server Card::unreadable wire shape (web/task_list.rs:139-148, web.rs:1763-1795).
  const storedUnreadableRow = {
    ...wireBase,
    identity: {
      ...wireIdentity,
      id: "corrupt-stored-task",
      reference: "roadmap#011",
      repository: "fixture/roadmap",
    },
    number: 11,
    reference: "roadmap#011",
    version: 2,
    phase: "error",
    queuePriority: "normal",
    title: "Unreadable task",
    stateLabel: "Error",
    attention: "attention",
    waitDetail: "Stored task failed validation. Restore it from a verified backup.",
    wait: null,
    stateSinceMs: null,
    latestEventAtMs: null,
    lifecycle: {
      steps: [],
      admittedAtMs: null,
      finishedAtMs: null,
      reviewRound: null,
      worker: null,
      reviewer: null,
      transcript: null,
    },
    question: null,
    hold: null,
    pullRequest: null,
    dependencyStatus: { blocking: false, dependencies: [], prerequisiteWait: null },
    dependencyEdits: { setDependencies: false, setPrerequisiteWait: false },
  };
  const incompatibleRow = {
    ...wireBase,
    identity: {
      ...wireIdentity,
      id: "incompatible-task",
      reference: "roadmap#012",
      repository: "fixture/roadmap",
    },
    number: 12,
    reference: "roadmap#012",
    phase: "future_phase",
  };

  const warn = t.mock.method(console, "warn", (..._args: unknown[]) => {});
  const parserTransport = createRustBoardTransport(async () =>
    Response.json([healthyRow, storedUnreadableRow, incompatibleRow, null]),
  );
  const parsedResult = await parserTransport.listResult(new AbortController().signal);
  assert.deepEqual(
    parsedResult.tasks.map((row) => row.identity.id),
    ["healthy-task", "corrupt-stored-task"],
  );
  assert.deepEqual(parsedResult.unreadable, [
    { label: "roadmap#012 · incompatible-task", field: "phase" },
    { label: "row #4", field: null },
  ]);
  assert.equal(
    parsedResult.diagnostic,
    "Task list partial: 2 unreadable task rows (roadmap#012 · incompatible-task: phase, row #4).",
  );
  assert.deepEqual(
    (await parserTransport.list(new AbortController().signal)).map((row) => row.identity.id),
    ["healthy-task", "corrupt-stored-task"],
  );
  assert.equal(warn.mock.callCount(), 2);
  const fourBadTransport = createRustBoardTransport(async () =>
    Response.json([
      {
        ...incompatibleRow,
        identity: { ...incompatibleRow.identity, id: "bad-1" },
        reference: "roadmap#101",
      },
      {
        ...incompatibleRow,
        identity: { ...incompatibleRow.identity, id: "bad-2" },
        reference: "roadmap#102",
      },
      {
        ...incompatibleRow,
        identity: { ...incompatibleRow.identity, id: "bad-3" },
        reference: "roadmap#103",
      },
      {
        ...incompatibleRow,
        identity: { ...incompatibleRow.identity, id: "bad-4" },
        reference: "roadmap#104",
      },
    ]),
  );
  assert.equal(
    (await fourBadTransport.listResult(new AbortController().signal)).diagnostic,
    "Task list partial: 4 unreadable task rows (roadmap#101 · bad-1: phase, roadmap#102 · bad-2: phase, roadmap#103 · bad-3: phase, +1 more).",
  );
  await assert.rejects(
    createRustBoardTransport(async () => Response.json({ unexpected: true })).listResult(
      new AbortController().signal,
    ),
    /invalid response/,
  );

  installNativeStubs();
  const { MainSurface } = await import("../client/queue");
  const fixture = planningFixture();
  let mode: "partial" | "all_unreadable" | "clean" | "fail" = "partial";
  const boardTransport = createRustBoardTransport(async () => {
    if (mode === "fail") return new Response("unavailable", { status: 503 });
    if (mode === "all_unreadable") return Response.json([incompatibleRow]);
    if (mode === "clean") return Response.json([healthyRow]);
    return Response.json([healthyRow, storedUnreadableRow, incompatibleRow]);
  });
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const h = React.createElement;
  const renderBoard = () =>
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: fixture.invoke,
        children: h(MainSurface, {
          theme: { colors: boardDarkFull },
          layout: { compact: false },
          ...rustSurfaceProps(client, boardTransport),
        }),
      }),
    });
  const ui = mount(renderBoard());
  t.after(() => {
    ui.update(h(React.Fragment));
    client.clear();
  });

  const nodeText = (node: HostNode | string): string =>
    typeof node === "string" ? node : node.children.map(nodeText).join("");
  const alerts = () =>
    ui
      .ofType("Text")
      .filter((node) => node.props.accessibilityRole === "alert")
      .map(nodeText);

  await waitForLabel(ui, "Queue, 1");
  await waitForLabel(ui, "Needs you, 1");
  assert.ok(
    alerts().some((message) =>
      message.includes(
        "Task list partial: 1 unreadable task row (roadmap#012 · incompatible-task: phase).",
      ),
    ),
    `expected partial task list alert, got: ${JSON.stringify(alerts())}`,
  );

  ui.press("Queue, 1");
  await waitForLabel(ui, "Queue list");
  assert.match(nodeText(ui.get("Queue list")), /1 item/);
  assert.match(nodeText(ui.get("Queue list")), /Healthy queued task/);

  ui.press("Needs you, 1");
  await waitForLabel(ui, "Needs you list");
  assert.match(nodeText(ui.get("Needs you list")), /1 item/);
  assert.match(nodeText(ui.get("Needs you list")), /Unreadable task/);

  // Remounting with the same cache (e.g. returning from Settings) keeps the partial diagnostic.
  ui.update(h(React.Fragment));
  ui.update(renderBoard());
  await waitForLabel(ui, "Queue, 1");
  assert.ok(
    alerts().some((message) => message.includes("Task list partial: 1 unreadable task row")),
    "remounting retains the cached partial diagnostic",
  );

  // A subsequent failed refetch retains the partial rows and diagnostic alongside the retry card.
  mode = "fail";
  await client.invalidateQueries({ queryKey: rustTaskListKey, exact: true });
  ui.press("Queue, 1");
  await waitForLabel(ui, "Retry loading engine tasks");
  assert.ok(
    alerts().some((message) => message.includes("Task list partial: 1 unreadable task row")),
    "a failed refresh keeps the partial diagnostic for the retained rows",
  );
  assert.match(nodeText(ui.get("Queue list")), /Healthy queued task/);

  // If every row fails to parse, zero counts stay honest alongside the partial-list alert.
  mode = "all_unreadable";
  await client.invalidateQueries({ queryKey: rustTaskListKey, exact: true });
  await waitForLabel(ui, "Queue, 0");
  assert.ok(
    alerts().some((message) => message.includes("Task list partial: 1 unreadable task row")),
    "an all-unreadable list still warns that the zero count is partial",
  );

  // A clean refresh clears the unreadable-row diagnostic while keeping healthy tasks and counts.
  mode = "clean";
  await client.invalidateQueries({ queryKey: rustTaskListKey, exact: true });
  await eventually(
    () => !alerts().some((message) => message.includes("Task list partial")),
    "a clean task list refresh clears the partial diagnostic",
  );
  assert.ok(ui.get("Queue, 1"));
  assert.match(nodeText(ui.get("Queue list")), /Healthy queued task/);
});
