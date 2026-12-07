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
import { planningEngine } from "./support/rust-planning-engine";

test("the built dark Board shows runways and resumes operator gates", async () => {
  const assets = await mkdtemp(join(tmpdir(), "lane-runway-board-"));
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
  const decisions = new Map<string, unknown>();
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
  // Click until the expected effect lands. React Native Web only hands the
  // press responder its latest `disabled` flag in a passive effect, so the
  // DOM can show an enabled button before a click registers. Under parallel
  // load that gap is wide enough for a poll-then-click to fall into it and
  // be swallowed, with the button staying enabled. Retrying while the
  // button stays enabled models a user clicking again; once a click
  // registers the lane control disables itself, so no double submit.
  const clickUntil = async (
    label: string,
    effect: () => boolean,
    message: string,
  ) => {
    const deadline = Date.now() + 8_000;
    while (!effect() && Date.now() < deadline) {
      const target = control(label);
      if (target?.matches(':not([aria-disabled="true"])')) target.click();
      await delay(20);
    }
    assert.ok(effect(), `${message}: ${dom.window.document.body.textContent}`);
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
    await clickUntil(
      "Resume lane at gate",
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
