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
        instructions: "Check the rollout dashboard, then tell the planner the result.",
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
  targets: [{
    type: "task",
    projectId: "peer",
    taskId: "peer-task",
    progress: {
      state: "queued",
      taskId: "peer-task",
      taskReference: "peer#42",
      reason: null,
    },
  }],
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

test("the built dark Board shows sequence waits and keeps check-ins out of the Inbox", async () => {
  const assets = await mkdtemp(join(tmpdir(), "lane-sequence-board-"));
  const dom = new JSDOM("<!doctype html><div id='root'></div>", {
    url: "http://127.0.0.1",
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  const engine = planningEngine();
  engine.setProjectSettings("acowtancy", { archived: true });
  engine.setProjectSettings("orchard", { archived: true });
  const sequences = {
    paused: fixtureSequence("paused", "pending"),
    halted: fixtureSequence("halted", "halted"),
    running: fixtureSequence("running", "active"),
    checkpoint: {
      ...fixtureSequence("checkpoint", "reached"),
      handoff: { id: "checkpoint-checkin", recommendation: null },
    },
  };
  sequences.running.steps.splice(1, 0, peerCheckpoint);
  const titles = {
    paused: "Parked rollout",
    halted: "Drift review",
    running: "Current rollout",
    checkpoint: "Operator review",
  };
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
  const encoder = new TextEncoder();
  let stream: ReadableStreamDefaultController<Uint8Array> | undefined;
  const fetcher: typeof fetch = async (input, options) => {
    const path = String(input).replace(/^\/api\/engine/, "");
    if (path === "/theme") return Response.json({ theme: null });
    if (path === "/tasks") {
      return Response.json([{
        identity: {
          id: "peer-task", reference: "peer#42", repository: "example/peer", base: "main",
        },
        phase: "working", version: 2, wait: null, attention: "active",
        nextCheckAt: null, question: null, stateLabel: "Working",
        stateSinceMs: null, hold: null,
        lifecycle: {
          steps: [], admittedAtMs: null, finishedAtMs: null,
          reviewRound: null, worker: null, reviewer: null,
        },
      }]);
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
        sequences,
      });
    }
    if (path.startsWith("/planning/nucleus/history/lane/"))
      return Response.json([]);
    if (path.startsWith("/planning/nucleus/decisions")) {
      decisionReads += 1;
      return Response.json([...decisions.values()]);
    }
    if (
      path.endsWith("/authorizations") ||
      path.endsWith("/synthetic-grant/revoke")
    ) {
      writes.push({ path, body: JSON.parse(String(options?.body)) });
      sequences.paused.authorization = path.endsWith("/revoke")
        ? null
        : {
            revision: 7,
            id: "synthetic-grant",
            state: "active",
            startStepId: "paused-stage",
            endStepId: "paused-checkpoint",
          };
      return Response.json({ revision: 7 });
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
      if (entry.checkin.id === "continue") {
        sequences.checkpoint.status = "complete";
        sequences.checkpoint.barrier = null;
        sequences.checkpoint.steps.forEach((step) => {
          step.status = "done";
        });
      }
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
    await eventually(
      () => plan().includes("Waiting at checkpoint"),
      "plan sequence waits",
    );
    assert.match(
      plan(),
      /Paused · Ship the change.*Halted · Ship the change.*Ship the change · 0\/1 done.*Waiting at checkpoint · Verify rollout/,
    );
    assert.ok(
      plan().includes("Check the rollout dashboard, then tell the planner the result."),
      "plan shows the checkpoint instructions",
    );

    await eventually(() => plan().includes("peer#42 · working"), "plan shows live peer progress");
    await click("Planning, 4 open lanes");
    await click("Open lane Current rollout");
    await eventually(
      () => control("Lane sequence")?.textContent?.includes("peer#42 · working"),
      "roadmap lane shows peer target progress",
    );
    await click("Back to Planning");
    await click("Open lane Parked rollout");
    await click("Go ahead up to Verify rollout");
    await click("Revoke sequence authorization");
    await eventually(() => writes.length === 2, "revocation submitted");
    assert.deepEqual(writes.splice(0), [
      {
        path: "/planning/nucleus/lanes/paused/sequence/authorizations",
        body: { revision: 7, startStepId: "paused-stage", driftWakeupId: null },
      },
      {
        path: "/planning/nucleus/lanes/paused/sequence/authorizations/synthetic-grant/revoke",
        body: { revision: 7, reason: "Revoked in Board" },
      },
    ]);

    // The checkpoint lane points at the planner thread. Its check-in never
    // becomes a Board or Inbox card, even when a legacy decision still exists.
    await click("Back to Planning");
    await click("Open lane Operator review");
    await eventually(
      () =>
        control("Lane sequence")?.textContent?.includes(
          "Discuss in the planner thread",
        ),
      "checkpoint lane points at the planner thread",
    );
    assert.ok(
      control("Lane sequence")?.textContent?.includes(
        "Check the rollout dashboard, then tell the planner the result.",
      ),
      "lane detail shows the checkpoint instructions",
    );
    await eventually(() => decisionReads > 0, "decisions read");
    assert.equal(
      dom.window.document.querySelectorAll('[aria-label^="Check-in for"]')
        .length,
      0,
    );
    assert.equal(
      dom.window.document.body.textContent?.includes("Check-in in Inbox"),
      false,
    );
    assert.deepEqual(writes.splice(0), []);
  } finally {
    stream?.close();
    dom.window.close();
    await rm(assets, { recursive: true, force: true });
  }
});
