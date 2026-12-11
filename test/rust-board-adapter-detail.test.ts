import { plans as contract_plans, planGet as contract_planGet } from "../shared/board-contracts";
import { leadBoard as contract_leadBoard } from "../shared/board-contracts";
import {
  decisionList as contract_decisionList,
  decisionGet as contract_decisionGet,
} from "../shared/board-contracts";
import {
  laneDocumentEdit as contract_laneDocumentEdit,
  laneDocumentGet as contract_laneDocumentGet,
} from "../shared/board-contracts";
import { itemGet as contract_itemGet } from "../shared/board-contracts";
import { createHash } from "node:crypto";
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { installNativeStubs, mount } from "./support/render";
import { waitFor } from "./support/fixtures";
import { createRustApi } from "../client/web/rust-api";
import { createRustAdapter } from "../client/web/rust-adapter";
import { rustSurfaceProps } from "./support/rust-surface";
import { listenForPlanningIssues } from "../client/web/rust-planning";
import { engine, projectKey } from "./support/rust-board-engine";

void test("long Rust decision questions retain their full detail and their healthy siblings", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  for (const length of [4001, 48001]) {
    const question = "Q".repeat(length);
    fake.questions.set("lantern", question);
    const rows = await adapter.rpc(contract_decisionList, { status: "open" });
    assert.equal(rows.length, 2);
    assert.equal(rows[0]?.question, "Which path should we take?");
    const clipped = rows[1]?.question ?? "";
    assert.ok(clipped.length <= 4000);
    assert.ok(clipped.startsWith("Q".repeat(100)));
    assert.ok(clipped.endsWith("\u2026[question clipped to 4000 characters; see details]"));
    const detail = await adapter.rpc(contract_decisionGet, { id: "d-lantern" });
    assert.equal(detail?.details, question);
  }
});

void test("relayed decision quotes survive the engine wire and adapter", async () => {
  const fake = engine();
  const quote = "Approved in chat.\n" + "Details ".repeat(80);
  const fetcher: typeof fetch = async (url, init) => {
    if (String(url).endsWith("/planning/lantern/decisions")) {
      return Response.json([
        {
          id: "d-lantern",
          projectId: "lantern",
          author: "planner",
          question: "Which path?",
          createdAtMs: 1000,
          options: [
            { id: "first", label: "First" },
            { id: "second", label: "Second" },
          ],
          answer: {
            optionId: "first",
            author: "planner",
            answeredAtMs: 2000,
            note: null,
            relayed: quote,
          },
        },
      ]);
    }
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  assert.equal(
    (await adapter.rpc(contract_decisionGet, { id: "d-lantern" }))?.answer?.relayed,
    quote,
  );
});

void test("Rust custom answers and long notes survive list and detail guards with task links", async () => {
  const fake = engine();
  const note = "n".repeat(4001);
  const fetcher: typeof fetch = async (url, init) => {
    if (String(url).includes("/planning/lantern/decisions")) {
      return Response.json([
        {
          id: "d-lantern",
          projectId: "lantern",
          author: "planner",
          authorLabel: "Planner",
          question: "Which path?",
          createdAtMs: 1000,
          options: [
            { id: "first", label: "First" },
            { id: "second", label: "Second" },
          ],
          answer: {
            answer: "A different path",
            basedOnOptionId: "first",
            note,
            author: "operator",
            answeredAtMs: 2000,
          },
          task: { taskId: "t-example", taskVersion: 1 },
        },
      ]);
    }
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const list = await adapter.rpc(contract_decisionList, { status: "answered" });
  const detail = await adapter.rpc(contract_decisionGet, { id: "d-lantern", project: "lantern" });
  for (const view of [list.find((row) => row.id === "d-lantern"), detail]) {
    assert.equal(view?.answer?.text, "A different path");
    assert.equal(view?.answer?.note, note);
    assert.deepEqual(view?.links.tasks, ["t-example"]);
    assert.equal(view?.projectKey, "lantern");
    assert.deepEqual(
      view?.choices?.map((choice) => "id" in choice && choice.id),
      ["first", "second"],
    );
  }
});

void test("lane detail reads the full stored Markdown and edits use the native byte limit", async () => {
  const key = "delivery";
  const project = "lantern";
  const address = { project, key };
  const text = "é".repeat(2_000_000);
  const fake = engine({
    [project]: {
      key,
      version: 1,
      document: text,
      title: "Delivery",
      aim: "Ship",
      status: "open",
    },
  });
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const saved = await adapter.rpc(contract_laneDocumentGet, address);
  assert.equal(saved?.text.length, text.length);
  assert.equal(saved?.digest, "sha256:" + createHash("sha256").update(text).digest("hex"));
  const edit = { ...address, version: 1, text, author: "planner" };
  assert.doesNotThrow(() => contract_laneDocumentEdit.input.parse(edit));
  assert.throws(
    () => contract_laneDocumentEdit.input.parse({ ...edit, text: text + "x" }),
    /4,000,000 UTF-8 bytes/,
  );
});

void test("planning detail reads the requested revision from the scoped store history", async () => {
  const fake = engine();
  const project = "lantern";
  const key = "delivery";
  const step = {
    key,
    horizon: "now",
    statusNote: "Original note",
    doneWhen: "Tests pass",
  };
  const original = { version: 1, lanes: [step] };
  const lane = {
    key,
    version: 1,
    title: "Delivery",
    aim: "Ship",
    document: "First draft",
    status: "open",
  };
  const history = (action: string, sequence: number, snapshot: unknown) => ({
    sequence,
    action,
    snapshot,
    actor: "planner",
    atMs: 1000 * sequence,
  });
  const previous = {
    project,
    version: 3,
    entries: [{ lane: key, note: "Imported", horizon: "now" }],
    author: "original planner",
    createdAt: "2026-09-12T19:00:00.000Z",
  };
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    if (path.endsWith("/planning/lantern/history/plan/lantern"))
      return Response.json([
        history("set", 8, original),
        { ...history("import", 9, original), actor: "importer" },
        history("set", 12, { version: 2, lanes: [] }),
        history("legacy_version", 15, previous),
        history("import", 16, { ...original, version: 3 }),
      ]);
    if (path.endsWith("/planning/lantern/history/lane/delivery"))
      return Response.json([
        history("put", 6, lane),
        {
          ...history("status", 7, { ...lane, status: "done", note: "Shipped" }),
          actor: "closer",
        },
        history("put", 10, { ...lane, version: 2, document: "Second draft" }),
      ]);
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const plan = await adapter.rpc(contract_planGet, { project, version: 1 });
  assert.deepEqual(plan, {
    project,
    version: 1,
    entries: [
      {
        lane: key,
        horizon: "now",
        doneWhen: step.doneWhen,
        note: step.statusNote,
      },
    ],
    author: "planner",
    createdAt: new Date(8000).toISOString(),
  });
  assert.deepEqual(await adapter.rpc(contract_planGet, { project, version: 3 }), previous);
  const doc = await adapter.rpc(contract_laneDocumentGet, {
    project,
    key,
    version: 1,
  });
  assert.deepEqual(doc, {
    key,
    version: 1,
    text: lane.document,
    author: "planner",
    createdAt: new Date(6000).toISOString(),
    digest: "sha256:" + createHash("sha256").update(lane.document).digest("hex"),
  });
  await assert.rejects(
    adapter.rpc(contract_planGet, { project, version: 4 }),
    /Version 4.*unavailable/,
  );
  await assert.rejects(
    adapter.rpc(contract_laneDocumentGet, { project, key, version: 4 }),
    /Version 4.*unavailable/,
  );
});

void test("current lane metadata follows the matching stored revision on read and save", async () => {
  const project = "lantern";
  const key = "delivery";
  const lane = {
    key,
    version: 1,
    title: "Delivery",
    aim: "Ship",
    document: "First",
    status: "open" as const,
  };
  const fake = engine({ [project]: lane });
  let unavailable = false;
  let legacy = false;
  const history = () => [
    {
      sequence: 1,
      actor: "planner",
      atMs: 1000,
      action: "put",
      snapshot: { ...lane, version: 1, document: "First" },
    },
    { sequence: 2, actor: "editor", atMs: 2000, action: "put", snapshot: { ...lane } },
    ...(legacy
      ? [
          {
            sequence: 3,
            actor: "importer",
            atMs: 3000,
            action: "legacy_version",
            snapshot: {
              key,
              version: lane.version,
              text: lane.document,
              digest: `sha256:${"0".repeat(64)}`,
              author: "original",
              createdAt: "",
            },
          },
        ]
      : []),
  ];
  const paths: string[] = [];
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      const path = String(url);
      paths.push(path);
      if (path.endsWith(`/planning/${project}/history/lane/${key}`)) {
        return unavailable
          ? new Response("unavailable", { status: 503 })
          : Response.json(history());
      }
      return fake.fetcher(url, init);
    }),
  );
  const address = { project, key };
  const first = await adapter.rpc(contract_laneDocumentGet, address);
  assert.equal(first?.author, "planner");
  assert.equal(first?.createdAt, new Date(1000).toISOString());
  const saved = await adapter.rpc(contract_laneDocumentEdit, {
    ...address,
    version: 1,
    text: "Second",
    author: "ignored",
  });
  assert.equal(saved.author, "editor");
  assert.equal(saved.createdAt, new Date(2000).toISOString());
  assert.deepEqual(await adapter.rpc(contract_laneDocumentGet, address), saved);
  legacy = true;
  const imported = await adapter.rpc(contract_laneDocumentGet, address);
  assert.equal(imported?.author, "original");
  assert.equal(imported?.createdAt, undefined);
  unavailable = true;
  const withoutHistory = await adapter.rpc(contract_laneDocumentGet, address);
  assert.equal(withoutHistory?.text, "Second");
  assert.equal(withoutHistory?.author, undefined);
  assert.equal(withoutHistory?.createdAt, undefined);
  assert.ok(!paths.some((path) => /\/settings\/(storage|dispatch|profiles|hosts)/.test(path)));
});

void test("unreadable planning records leave healthy siblings readable in lists and detail", async () => {
  const fake = engine();
  let badStep = false;
  const fetcher: typeof fetch = async (url, init) => {
    const response = await fake.fetcher(url, init);
    const path = String(url);
    if (!path.includes("/planning/lantern/")) return response;
    const data = await response.json();
    if (path.endsWith("/plan")) {
      data.documents.unshift({ key: "bad-lane", document: null });
      if (badStep) data.lanes.push({ key: "bad-step", horizon: "unknown" });
    } else if (path.endsWith("/item-cards")) {
      data.unshift({ ...data[0], id: "bad-item", lanes: ["invalid/key"] });
    } else if (path.endsWith("/decisions")) {
      data.unshift({ ...data[0], id: "bad-decision", options: null });
    }
    return Response.json(data);
  };
  const notices = new Map<string, string[]>();
  const adapter = createRustAdapter(createRustApi(fetcher));
  listenForPlanningIssues(adapter.rust, (collection, issues) => notices.set(collection, issues));
  const plans = await adapter.rpc(contract_plans, {});
  assert.equal(plans.length, 2);
  assert.deepEqual(
    plans.find((plan) => plan.project === "lantern")?.laneViews?.map((l) => l.key),
    ["delivery"],
  );
  const doc = await adapter.rpc(contract_laneDocumentGet, {
    project: "lantern",
    key: "delivery",
  });
  assert.equal(doc?.text, "Fixture Markdown");
  const leads = await adapter.rpc(contract_leadBoard, {});
  assert.deepEqual(
    leads.cards.map((card) => card.projectKey),
    // Each project carries its open lead and its promoted papercut (nucleus#2031).
    [projectKey("Orbit_Main"), projectKey("Orbit_Main"), "lantern", "lantern"],
  );
  assert.ok(leads.activity?.every((activity) => activity.id !== "bad-item"));
  assert.equal((await adapter.rpc(contract_itemGet, { id: "i-lantern" }))?.title, "An idea");
  assert.equal((await adapter.rpc(contract_decisionList, {})).length, 2);
  assert.equal((await adapter.rpc(contract_decisionGet, { id: "d-lantern" }))?.id, "d-lantern");
  assert.match(notices.get("Plans")?.join() ?? "", /lantern lane bad-lane/);
  assert.match(notices.get("Items")?.join() ?? "", /lantern item bad-item/);
  assert.match(notices.get("Decisions")?.join() ?? "", /lantern decision bad-decision/);
  badStep = true;
  const intact = await adapter.rpc(contract_plans, {});
  // The unreadable step withholds this read; the last readable plan stays, and the failure is reported.
  assert.deepEqual(
    intact.map((plan) => plan.project).sort(),
    [projectKey("Orbit_Main"), "lantern"].sort(),
  );
  assert.deepEqual(
    intact.find((plan) => plan.project === "lantern")?.laneViews?.map((l) => l.key),
    ["delivery"],
  );
  assert.match(notices.get("Plans")?.join() ?? "", /lantern plan step bad-step/);
  assert.equal(fake.writes.length, 0);
});

void test("a board click and action address the selected project's colliding decision and items", async (t) => {
  const fake = engine();
  const answers = new Map<string, string>();
  const dropped = new Map<string, { reason: string | null; disposition: string }>();
  const parked = new Set<string>();
  const assessments: unknown[] = [];
  const calls: string[] = [];
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    const match =
      /\/planning\/([^/]+)\/(decisions|items|item-cards)(?:\/(shared|cut)(?:\/(answer|drop|park|assess))?)?(?:\?pending=true)?$/.exec(
        path,
      );
    if (!match) return fake.fetcher(url, init);
    const project = match[1];
    if (project === undefined) return fake.fetcher(url, init);
    calls.push(path);
    if (match[2] === "decisions") {
      if (match[4] === "answer") answers.set(project, JSON.parse(String(init?.body)).optionId);
      const record = {
        id: "shared",
        projectId: project,
        author: "planner",
        question: project + " decision",
        options: [
          { id: "first", label: "First" },
          { id: "second", label: "Second" },
        ],
        createdAtMs: 10,
        answer: answers.has(project)
          ? {
              optionId: answers.get(project),
              note: null,
              author: "operator",
              answeredAtMs: 20,
            }
          : null,
      };
      return Response.json(
        match[4] ? record : path.endsWith("?pending=true") && record.answer ? [] : [record],
      );
    }
    if (match[4] === "assess") {
      assessments.push({ project, ...JSON.parse(String(init?.body)) });
    }
    if (match[4] === "park") parked.add(project);
    if (match[4] === "drop") dropped.set(project, JSON.parse(String(init?.body)));
    const item = {
      id: "shared",
      title: project + " lead",
      body: project + " lead body",
      kind: "lead",
      state: "open",
      author: "planner",
      lanes: [],
      version: 1,
      createdAtMs: 10,
    };
    const cut = {
      ...item,
      id: "cut",
      title: project + " cut",
      body: project + " cut body",
      kind: "papercut",
      state: dropped.has(project) ? "dropped" : parked.has(project) ? "parked" : "open",
      reason: parked.has(project) ? "Later" : null,
      ...dropped.get(project),
    };
    if (match[2] === "item-cards")
      return Response.json(
        [item, cut].map(({ body, ...record }) => ({ ...record, preview: body })),
      );
    return Response.json(match[3] === "shared" ? item : cut);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  installNativeStubs();
  const { MainSurface } = await import("../client/queue");
  const { bindBoardShell } = await import("../client/shell");
  const web = await import("../client/web/shell");
  bindBoardShell({ ...web, Icon: () => null });
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const h = React.createElement;
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(web.WebContext.Provider, {
        value: { transport: adapter, settings: false },
        children: h((props) => props.children, {
          children: h(MainSurface, {
            theme: { colors: new Proxy({}, { get: () => "#123" }) as never },
            layout: { compact: false },
            ...rustSurfaceProps(client, fetcher),
          }),
        }),
      }),
    }),
  );
  t.after(() => {
    ui.update(h(React.Fragment));
    client.clear();
    installNativeStubs();
  });
  const visible = async (label: string | RegExp) => {
    await waitFor(() => Boolean(ui.query(label)), 4000, String(label)).catch((error) => {
      throw new Error(
        `${String(error)}; board text: ${ui.text()}; calls: ${calls.slice(-10).join(", ")}`,
      );
    });
  };

  const press = async (label: string | RegExp) => {
    await visible(label);
    ui.press(label);
  };
  await press(/^Needs you, 2$/);
  await press(/^Decision: lantern decision,/);
  await press("Use option: Second");
  await press("Answer");
  await waitFor(() => answers.size > 0, 4000, "decision answer");
  assert.deepEqual([...answers], [["lantern", "second"]]);
  await press(/^Leads, 2$/);
  await press(/^Lead: lantern lead,/);
  await waitFor(() => ui.text().includes("lantern lead body"), 4000, "second project lead");
  await press(/^Papercuts, 2$/);
  await press(/^Papercut: Orbit_Main cut,/);
  await press("Send papercut to planner");
  await waitFor(() => assessments.length > 0, 4000, "assessment sent");
  assert.deepEqual(assessments, [
    {
      project: "Orbit_Main",
      version: 1,
    },
  ]);
  await press(/^Papercut: lantern cut,/);
  await press("Park papercut");
  await visible("Park reason");
  ui.type("Park reason", "Later");
  await press("Park");
  await visible("Reopen papercut");
  assert.ok(ui.query("State: Parked"));
  await press("Open drop for papercut");
  await press("Drop papercut");
  await waitFor(() => dropped.size > 0, 4000, "papercut closed");
  assert.deepEqual(
    [...dropped],
    [["lantern", { reason: null, disposition: "completed", version: 1 }]],
  );
  const saved = await adapter.rpc(contract_itemGet, {
    id: "cut",
    project: "lantern",
  });
  assert.equal(saved.disposition, "completed");
  assert.equal(saved.reason, null);
});
