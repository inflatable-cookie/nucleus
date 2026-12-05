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

test("the built dark Board shows sequence waits and submits fenced lane and Inbox actions", async () => {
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
    checkpoint: fixtureSequence("checkpoint", "reached"),
  };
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
  const encoder = new TextEncoder();
  let stream: ReadableStreamDefaultController<Uint8Array> | undefined;
  const fetcher: typeof fetch = async (input, options) => {
    const path = String(input).replace(/^\/api\/engine/, "");
    if (path === "/theme") return Response.json({ theme: null });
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
    if (path.startsWith("/planning/nucleus/decisions"))
      return Response.json([...decisions.values()]);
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
    assert.match(plan(), /Paused.*Halted.*In progress.*Waiting at checkpoint/);
    assert.match(
      plan(),
      /Stage · Ship the change.*example#running · Working.*Checkpoint · Verify rollout/,
    );

    await click("Planning, 4 open lanes");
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

    await click("Needs you, 3");
    const checkinCard = (choice: CheckinChoice) => {
      const question = decisions.get(choice)?.question;
      if (!question) return undefined;
      return [
        ...dom.window.document.querySelectorAll(
          '[aria-label="Check-in for Nucleus"]',
        ),
      ].find((node) => node.textContent?.includes(question));
    };
    const awaiting = decisions.get("continue");
    assert.ok(awaiting);
    await eventually(
      () =>
        checkinCard("continue")?.textContent?.includes(
          "The planner is preparing the handoff.",
        ),
      "draft handoff visible",
    );
    const draft = checkinCard("continue");
    assert.ok(draft);
    assert.equal(Boolean(control("Continue", draft)), false);
    awaiting.checkin.summary =
      "Reviewed the rollout evidence and the upcoming work.";
    awaiting.checkin.recommendation = "continue";
    stream?.enqueue(encoder.encode("event: decisions\ndata: {}\n\n"));
    await eventually(() => {
      const card = checkinCard("continue");
      return card && control("Continue", card);
    }, "published handoff becomes actionable");

    for (const choice of ["continue", "redirect", "pause"] as const) {
      const card = checkinCard(choice);
      assert.ok(card);
      assert.match(card.textContent ?? "", /Reviewed the rollout evidence/);
      assert.match(card.textContent ?? "", /Recommended/);
      await click(options.find(({ id }) => id === choice)?.label ?? "", card);
      if (choice === "redirect") {
        const field = card.querySelector("textarea");
        assert.ok(field);
        assert.equal(
          control("Send direction", card)?.getAttribute("aria-disabled"),
          "true",
        );
        const setter = Object.getOwnPropertyDescriptor(
          dom.window.HTMLTextAreaElement.prototype,
          "value",
        )?.set;
        setter?.call(field, " Review the staged rollout ");
        field.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
        await click("Send direction", card);
      }
      await eventually(
        () => !card.isConnected,
        `${choice} closes its Inbox card`,
      );
    }
    await click("Projects");
    await eventually(
      () => plan().includes("Sequence complete"),
      "answer updates the plan",
    );
    assert.deepEqual(writes, [
      {
        path: "/planning/nucleus/checkins/continue/answer",
        body: { optionId: "continue", reason: null },
      },
      {
        path: "/planning/nucleus/checkins/redirect/answer",
        body: { optionId: "redirect", reason: "Review the staged rollout" },
      },
      {
        path: "/planning/nucleus/checkins/pause/answer",
        body: { optionId: "pause", reason: null },
      },
    ]);
  } finally {
    stream?.close();
    dom.window.close();
    await rm(assets, { recursive: true, force: true });
  }
});
