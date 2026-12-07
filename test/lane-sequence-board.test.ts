import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { webcrypto } from "node:crypto";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { test } from "node:test";
import { promisify } from "node:util";
import { JSDOM } from "jsdom";
import { sequenceProgress } from "../shared/lane-sequence";
import type {
  CheckinChoice,
  LaneSequence,
} from "../shared/schema/lane-sequences";
import { planningEngine } from "./support/rust-planning-engine";

const fixtureSequence = (
  key: string,
  status: LaneSequence["status"],
): LaneSequence => {
  const stage = `${key}-stage`;
  const checkpoint = `${key}-checkpoint`;
  return {
    revision: 7,
    status,
    barrier: status === "reached" ? checkpoint : stage,
    steps: [
      {
        id: stage,
        type: "stage",
        title: "Ship the change",
        instructions: "",
        status:
          status === "reached"
            ? "done"
            : status === "active" || status === "halted"
              ? status
              : "pending",
        leads: [{ leadId: `${key}-lead`, taskId: `${key}-task` }],
      },
      {
        id: checkpoint,
        type: "checkpoint",
        title: "Verify rollout",
        instructions:
          "Check the rollout dashboard, then tell the planner the result.",
        status: status === "reached" ? "reached" : "pending",
        leads: [],
      },
    ],
    authorization:
      status === "active"
        ? {
            id: "fixture-grant",
            state: "active",
            revision: 7,
            startStepId: stage,
            endStepId: checkpoint,
          }
        : null,
    materialDriftWakeupId: null,
    driftPaused: false,
    redirectPending: false,
    handoff: null,
    tasks: {
      [`${key}-task`]: {
        reference: `example#${key}`,
        phase: status === "reached" ? "done" : "working",
      },
    },
  };
};

test("sequence progress distinguishes waits and the authorization actions they allow", () => {
  const paused = fixtureSequence("delivery", "pending");
  const drift = {
    ...fixtureSequence("delivery", "halted"),
    materialDriftWakeupId: "drift-wakeup",
  };
  const goAhead = {
    kind: "authorize",
    revision: 7,
    startStepId: "delivery-stage",
    driftWakeupId: null,
  };
  const cases = [
    { sequence: paused, wait: "Paused", action: goAhead },
    { sequence: drift, wait: "Halted", action: null },
    {
      sequence: { ...drift, driftPaused: true },
      wait: "Paused",
      action: { ...goAhead, driftWakeupId: "drift-wakeup" },
    },
    {
      sequence: { ...paused, redirectPending: true },
      wait: "Paused for revision",
      action: null,
    },
    {
      sequence: fixtureSequence("delivery", "reached"),
      wait: "Waiting at checkpoint",
      action: null,
    },
    {
      sequence: fixtureSequence("delivery", "active"),
      wait: "In progress",
      action: { kind: "revoke", revision: 7, authorizationId: "fixture-grant" },
    },
  ];
  for (const { sequence, wait, action } of cases) {
    assert.deepEqual(sequenceProgress(sequence), {
      wait,
      action,
      boundary: "Verify rollout",
      active: action?.kind === "revoke",
    });
  }
});

const peerCheckpoint: LaneSequence["steps"][number] = {
  id: "peer-check",
  type: "checkpoint",
  kind: "peer_work",
  title: "Wait for contract",
  instructions: "",
  status: "pending",
  leads: [],
  targets: [
    {
      type: "task",
      projectId: "peer",
      taskId: "peer-task",
      progress: {
        state: "queued",
        taskId: "peer-task",
        taskReference: "peer#42",
        reason: null,
      },
    },
  ],
};

test("peer work waits inside the grant and skips to the operator boundary", () => {
  const running = fixtureSequence("delivery", "active");
  const waiting = {
    ...running,
    status: "pending",
    barrier: peerCheckpoint.id,
    steps: [peerCheckpoint, ...running.steps],
  } satisfies LaneSequence;
  assert.equal(sequenceProgress(waiting).wait, "Waiting for peer work");
  const paused = { ...waiting, authorization: null };
  assert.equal(sequenceProgress(paused).boundary, "Verify rollout");
});

test("the built dark Board shows runways and resumes operator gates", async () => {
  const assets = await mkdtemp(join(tmpdir(), "lane-sequence-board-"));
  const dom = new JSDOM("<!doctype html><div id='root'></div>", {
    url: "http://127.0.0.1",
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  const engine = planningEngine();
  engine.setProjectSettings("acowtancy", { archived: true });
  engine.setProjectSettings("orchard", { archived: true });
  const titles = {
    ready: "Ready lane",
    running: "Running lane",
    gate: "Gate lane",
    paused: "Paused lane",
    drained: "Drained lane",
  };
  const runways = Object.fromEntries(
    Object.keys(titles).map((key) => [
      key,
      {
        state: key === "gate" ? "waiting_at_gate" : key,
        items: [
          {
            id: "done",
            position: 0,
            status: "done",
            type: "phase",
            title: "Earlier",
            intent: "Finished work",
          },
          {
            id: "current",
            position: 1,
            status: "current",
            type: key === "gate" ? "gate" : "phase",
            kind: key === "gate" ? "ui_check" : undefined,
            title: "Current work",
            intent: "Deliver",
          },
          ...[1, 2, 3, 4].map((n) => ({
            id: `next-${n}`,
            position: n + 1,
            status: "pending",
            type: "phase",
            title: `Next ${n}`,
            intent: "Later",
          })),
        ],
        history: [
          { actor: "Planner", atMs: 1000, summary: "Changed the plan" },
        ],
        stalled: key === "gate",
        churn: key === "gate",
        tasks: [
          {
            id: "task-1",
            phaseId: "current",
            reference: "fixture#1",
            phase: "working",
          },
        ],
      },
    ]),
  );
  const options = [
    { id: "continue", label: "Continue" },
    { id: "redirect", label: "Redirect" },
    { id: "pause", label: "Pause" },
  ];
  const recommendations: Record<CheckinChoice, CheckinChoice | null> = {
    continue: null,
    redirect: "redirect",
    pause: "pause",
  };
  const decisions = new Map(
    (["continue", "redirect", "pause"] satisfies CheckinChoice[]).map(
      (choice) => [
        choice,
        {
          id: `decision-${choice}`,
          question:
            choice === "continue"
              ? "Checkpoint · Verify rollout"
              : `Material drift · ${choice}`,
          author: "fixture-planner",
          authorLabel: "Fixture planner",
          projectId: "nucleus",
          createdAtMs: 100,
          options,
          answer: null,
          checkin: {
            id: choice,
            lane: choice === "continue" ? "checkpoint" : "halted",
            revision: 7,
            kind: choice === "continue" ? "checkpoint" : "material_drift",
            summary:
              choice === "continue"
                ? null
                : "Reviewed the rollout evidence and the upcoming work.",
            recommendation: recommendations[choice],
          },
        },
      ],
    ),
  );
  const writes: { path: string; body: unknown }[] = [];
  let decisionReads = 0;
  let runwayReads = 0;
  const encoder = new TextEncoder();
  let stream: ReadableStreamDefaultController<Uint8Array> | undefined;
  const fetcher: typeof fetch = async (input, options) => {
    const path = String(input).replace(/^\/api\/engine/, "");
    if (path === "/theme") return Response.json({ theme: null });
    if (path === "/tasks") {
      return Response.json([
        {
          identity: {
            id: "peer-task",
            reference: "peer#42",
            repository: "example/peer",
            base: "main",
          },
          phase: "working",
          version: 2,
          wait: null,
          attention: "active",
          nextCheckAt: null,
          question: null,
          stateLabel: "Working",
          stateSinceMs: null,
          hold: null,
          lifecycle: {
            steps: [],
            admittedAtMs: null,
            finishedAtMs: null,
            reviewRound: null,
            worker: null,
            reviewer: null,
          },
        },
      ]);
    }
    if (path === "/events") {
      return new Response(
        new ReadableStream({
          start(controller) {
            stream = controller;
            controller.enqueue(encoder.encode("event: refresh\ndata: {}\n\n"));
          },
        }),
        { headers: { "content-type": "text/event-stream" } },
      );
    }
    if (path === "/planning/nucleus/plan") {
      const lanes = Object.keys(titles).map((key) => ({
        key,
        horizon: "now",
        doneWhen: "Verified",
        statusNote: "",
      }));
      return Response.json({
        version: 1,
        idle: false,
        lanes,
        activeLanes: lanes,
        documents: Object.entries(titles).map(([key, title]) => ({
          key,
          title,
          version: 1,
          aim: "Deliver the work",
          document: "Review the rollout",
          status: "open",
        })),
        runways,
      });
    }
    if (path.startsWith("/planning/nucleus/history/lane/"))
      return Response.json([]);
    if (path.startsWith("/planning/nucleus/decisions")) {
      decisionReads += 1;
      return Response.json([...decisions.values()]);
    }
    if (path === "/planning/nucleus/lanes/gate/runway") {
      assert.equal(options?.cache, "no-store");
      runwayReads += 1;
      if (runwayReads === 1)
        return Response.json({ error: "Read unavailable" }, { status: 503 });
      return Response.json(runways.gate);
    }
    if (path.endsWith("/runway/resume")) {
      writes.push({ path, body: JSON.parse(String(options?.body)) });
      if (writes.length === 1)
        return Response.json({ error: "Temporary refusal" }, { status: 503 });
      return Response.json(runways.gate);
    }
    if (path.endsWith("/answer")) {
      const entry = [...decisions.values()].find(({ checkin }) =>
        path.endsWith(`/${checkin.id}/answer`),
      );
      if (!entry)
        return Response.json({ error: "Check-in is absent" }, { status: 404 });
      const body: unknown = JSON.parse(String(options?.body));
      writes.push({ path, body });
      decisions.delete(entry.checkin.id);
      return Response.json({
        ...entry,
        answer: {
          optionId: entry.checkin.id,
          note:
            entry.checkin.id === "redirect"
              ? "Review the staged rollout"
              : null,
          author: "operator",
          answeredAtMs: 300,
        },
      });
    }
    return engine.fetcher(input, options);
  };
  const control = (label: string, root: ParentNode = dom.window.document) =>
    root.querySelector<HTMLElement>(`[aria-label="${label}"]`);
  const eventually = async (check: () => unknown, label: string) => {
    const deadline = Date.now() + 8_000;
    while (!check() && Date.now() < deadline) await delay(20);
    assert.ok(check(), `${label}: ${dom.window.document.body.textContent}`);
  };
  const click = async (label: string, root?: ParentNode) => {
    await eventually(
      () => control(label, root)?.matches(':not([aria-disabled="true"])'),
      label,
    );
    control(label, root)?.click();
  };

  try {
    await promisify(execFile)(process.execPath, [
      "scripts/build-web.mjs",
      assets,
    ]);
    Object.assign(dom.window, {
      innerWidth: 1280,
      matchMedia: () =>
        Object.assign(new dom.window.EventTarget(), { matches: true }),
      fetch: fetcher,
      TextDecoder,
      TextEncoder,
      AbortController,
    });
    Object.defineProperty(dom.window, "crypto", { value: webcrypto });
    dom.window.eval(
      `(() => { ${await readFile(join(assets, "app.js"), "utf8")} })()`,
    );
    await click("Projects");
    await click("Plan in Nucleus");
    const plan = () => control("Nucleus plan")?.textContent ?? "";
    await eventually(() => plan().includes("Waiting at gate"), "runway states");
    for (const state of [
      "Ready",
      "Running",
      "Waiting at gate",
      "Paused",
      "Drained",
    ])
      assert.ok(plan().includes(state), state);
    for (const badge of ["Gate", "Stalled", "Churn"])
      assert.ok(plan().includes(badge), badge);
    assert.ok(plan().includes("fixture#1"));
    assert.ok(plan().includes("Next 3"));
    assert.ok(!plan().includes("Next 4"));
    await click("Planning, 5 open lanes");
    await click("Open lane Gate lane");
    await eventually(
      () => control("Lane runway")?.textContent?.includes("Changed the plan"),
      "history",
    );
    assert.match(
      control("Lane runway")?.textContent ?? "",
      /Planner.*Changed the plan/,
    );
    assert.ok(control("Lane runway")?.textContent?.includes("Next 4"));
    await click("Resume lane at gate");
    await eventually(() => runwayReads === 1, "failed direct runway read");
    await eventually(
      () => Boolean(control("Refresh lane after resume")),
      "refresh offered after failed read",
    );
    assert.equal(
      control("Resume lane at gate")?.getAttribute("aria-disabled"),
      "true",
    );
    assert.equal(writes.length, 1, "retained plan cannot rearm the gate");
    await click("Refresh lane after resume");
    await eventually(() => runwayReads === 2, "fresh runway read");
    await click("Resume lane at gate");
    await eventually(
      () => writes.length === 2,
      "resume rearmed after direct read",
    );
    assert.deepEqual(writes[0], {
      path: "/planning/nucleus/lanes/gate/runway/resume",
      body: { expectedGateId: "current" },
    });
    assert.deepEqual(writes[1], writes[0]);
  } finally {
    stream?.close();
    dom.window.close();
    await rm(assets, { recursive: true, force: true });
  }
});
