import { uiSnapshot as contract_uiSnapshot } from "../shared/board-contracts";
import { plans as contract_plans } from "../shared/board-contracts";
import { leadBoard as contract_leadBoard } from "../shared/board-contracts";
import { decisionList as contract_decisionList } from "../shared/board-contracts";
import { itemClosed as contract_itemClosed } from "../shared/board-contracts";
import { join } from "node:path";
import { webcrypto } from "node:crypto";
import { JSDOM } from "jsdom";
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { createRustBoardTransport, rustTaskFactsById } from "../client/web/rust-board";
import { rustSurfaceProps } from "./support/rust-surface";
import { withDispatchedTask } from "../shared/pipeline-board";
import { rustTaskCard } from "./support/rust-task-card";
import { installNativeStubs, mount } from "./support/render";
import { HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS } from "./support/budgets";
import { waitFor } from "./support/fixtures";
import { createRustApi } from "../client/web/rust-api";
import { createRustAdapter } from "../client/web/rust-adapter";
import { readProjectScope, writeProjectScope } from "../shared/project-scope";
import { rustPlanningProjects } from "../client/rust-contracts";
import { engine, projectKey, testColors, buildBoardBundle } from "./support/rust-board-engine";

void test("a saved filter keeps its owner across a registry collision and a fresh board mount", async (t) => {
  const fake = engine();
  let ids = ["p-orbit-main"];
  const fetcher: typeof fetch = async (url, init) => {
    const response = await fake.fetcher(url, init);
    if (!String(url).endsWith("/settings/projects")) return response;
    const settings = await response.json();
    const registry = settings.settings.value;
    const template = registry.projects.lantern;
    registry.projects = Object.fromEntries(
      ids.map((id) => [
        id,
        {
          ...template,
          name: id === "p-orbit-main" ? "Original" : "Arrival",
          repositories: [
            {
              ...template.repositories[0],
              path: "/work/" + id,
              origin: "example/" + id,
            },
          ],
        },
      ]),
    );
    return Response.json(settings);
  };
  installNativeStubs();
  const { MainSurface } = await import("../client/queue");
  const { bindBoardShell } = await import("../client/shell");
  const web = await import("../client/web/shell");
  bindBoardShell({ ...web, Icon: () => null });
  const storage = new Map<string, string>();
  const priorScope = readProjectScope(undefined);
  const priorStorage = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: {
      getItem: (key: string) => storage.get(key) ?? null,
      setItem: (key: string, value: string) => storage.set(key, value),
    },
  });
  t.after(() => {
    if (priorStorage) Object.defineProperty(globalThis, "localStorage", priorStorage);
    else Reflect.deleteProperty(globalThis, "localStorage");
    writeProjectScope(undefined, priorScope);
  });
  const key = "nucleus:project-scope";
  const seed = (selection: string) => storage.set(key, JSON.stringify({ projects: [selection] }));
  const saved = () => JSON.parse(storage.get(key) ?? "{}").projects;
  seed("rust:p-orbit-main");
  const h = React.createElement;
  const open = () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const adapter = createRustAdapter(createRustApi(fetcher));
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
    const close = () => {
      ui.update(h(React.Fragment));
      client.clear();
    };
    return { ui, client, close };
  };
  const wait = (test: () => boolean, label: string) =>
    waitFor(test, HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS, label);
  let board = open();
  t.after(() => {
    board.close();
    installNativeStubs();
  });
  await wait(
    () => Boolean(board.ui.query("Projects, Original")),
    "restore the previously saved filter",
  );
  assert.deepEqual(saved(), ["rust:p-orbit-main"]);
  ids = ["Orbit_Main", "p-orbit-main"];
  await board.client.refetchQueries({ queryKey: ["nucleus", "state"] });
  assert.ok(board.ui.query("Projects, Original"));
  board.close();
  board = open();
  await wait(
    () => Boolean(board.ui.query("Projects, Original")),
    "reload with both registry entries",
  );

  board.close();
  seed("p-orbit-main");
  board = open();
  await wait(
    () => board.ui.text().includes("uses an older format"),
    "an older filter asks for a new pick",
  );
  assert.deepEqual(saved(), ["p-orbit-main"]);
  board.ui.press("Projects, All projects");
  board.ui.press(/^Project Arrival,/);
  await wait(
    () => Boolean(board.ui.query("Projects, Arrival")),
    "a new pick binds to the chosen owner",
  );
  assert.deepEqual(saved(), ["rust:" + projectKey("Orbit_Main")]);
});

void test("Rust board loads scoped collections on entry and shares them across views", async (t) => {
  const fake = engine();
  fake.setSession({
    id: "planner-session",
    canEditSettings: false,
  });
  fake.denied.add("lantern");
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  // Settle the lantern refusal in this pairing first; later reads reuse it.
  await adapter.rpc(contract_decisionList, { status: "open" });
  fake.reads.length = 0;
  installNativeStubs();
  const { useBoardState } = await import("../client/board-state");
  const { useRecordQueries } = await import("../client/board/use-board-data");
  const { useInboxBoard } = await import("../client/board/inbox-list");
  const { createPushInvalidator } = await import("../client/web/rust-board");
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const invoke = (method: string, input: never) => {
    switch (method) {
      case "queue.ui-snapshot":
        return adapter.rpc(contract_uiSnapshot, input);
      case "queue.plans":
        return adapter.rpc(contract_plans, input);
      case "lead.board":
        return adapter.rpc(contract_leadBoard, input);
      case "decision.list":
        return adapter.rpc(contract_decisionList, input);
      default:
        throw new Error(`Unexpected board RPC ${method}`);
    }
  };
  const h = React.createElement;
  function Records(_props: { view: "needs" | "planning" | "leads" | "queue" }) {
    const { state } = useBoardState();
    const records = useRecordQueries();
    const inbox = useInboxBoard({
      state,
      selection: [],
      boardLeads: records.boardLeads,
      decisions: records.decisionsQuery.data,
      triageTag: null,
    });
    return h(
      "result",
      {},
      JSON.stringify({
        projects: state?.projects.map(({ key }) => key),
        needs: inbox.counts.needs,
        decisions: records.decisionsQuery.data?.map(({ question }) => question),
        leads: inbox.counts.leads,
        lanes: records.planQuery.data?.flatMap(
          ({ laneViews }) => laneViews?.map(({ title }) => title) ?? [],
        ),
      }),
    );
  }
  const render = (view: Parameters<typeof Records>[0]["view"]) =>
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: invoke as never,
        children: h((props) => props.children, {
          children: h(Records, { view }),
        }),
      }),
    });
  const ui = mount(render("queue"));
  t.after(() => {
    ui.update(h(React.Fragment));
    client.clear();
  });
  const wait = (pattern: RegExp) =>
    waitFor(() => pattern.test(ui.text()), HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS, pattern.source);
  await wait(
    new RegExp(
      projectKey("Orbit_Main") +
        String.raw`.*"needs":1.*Which path should we take.*"leads":1,"lanes":\["Delivery"\]`,
    ),
  );
  const scopedReads = [
    "GET /planning/Orbit_Main/decisions?pending=true",
    "GET /planning/Orbit_Main/item-cards",
    "GET /planning/Orbit_Main/milestones",
    "GET /planning/Orbit_Main/plan",
  ];
  assert.deepEqual(fake.planningReads().sort(), scopedReads);
  ui.update(render("planning"));
  ui.update(render("leads"));
  await client.refetchQueries({ queryKey: ["nucleus", "state"] });
  assert.deepEqual(
    fake.planningReads().sort(),
    scopedReads,
    "view changes and board revisions reuse the collections",
  );

  ui.update(render("queue"));
  const push = createPushInvalidator(client);
  push({ queryKey: ["nucleus", "decisions"] });
  await waitFor(
    () => fake.planningReads().length === 5,
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "decisions refresh outside Needs you",
  );
  assert.deepEqual(fake.planningReads().slice(4), [
    "GET /planning/Orbit_Main/decisions?pending=true",
  ]);
  assert.equal(await adapter.refreshSession(), false);
  push({ queryKey: ["nucleus"] });
  await waitFor(
    () => fake.planningReads().length === 9,
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "reconnect refresh",
  );
  assert.deepEqual(fake.planningReads().slice(5).sort(), scopedReads);
});

void test("Needs you uses the pending inventory and history retains older task decisions", async () => {
  const fake = engine();
  const fetcher: typeof fetch = async (url, init) => {
    const response = await fake.fetcher(url, init);
    if (!String(url).endsWith("/planning/lantern/decisions")) return response;
    const rows = await response.json();
    return Response.json([
      ...rows,
      {
        ...rows[0],
        id: "obsolete",
        task: { taskId: "old-task", taskVersion: 2 },
      },
    ]);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const pending = await adapter.rpc(contract_decisionList, { status: "open" });
  assert.deepEqual(
    pending.map((row) => row.id),
    ["d-Orbit_Main", "d-lantern"],
  );
  assert.ok((await adapter.rpc(contract_decisionList, {})).some((row) => row.id === "obsolete"));
});

void test("a fresh Rust board opens promoted and dropped items from the Closed filter", async (t) => {
  const fake = engine();
  const reopened: string[] = [];
  let dropped = true;
  const droppedCut = {
    id: "dropped-cut",
    kind: "papercut",
    author: "planner",
    title: "Dropped cut",
    body: "Gone",
    lanes: [],
    state: "dropped",
    disposition: "completed",
    reason: "Fixed elsewhere.",
    version: 30,
    createdAtMs: 10,
    updatedAtMs: 300,
  };
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    if (path === "/api/engine/planning/lantern/items/dropped-cut/reopen") {
      reopened.push(String(init?.body));
      dropped = false;
      return Response.json({ ...droppedCut, state: "open", version: 31 });
    }
    if (path === "/api/engine/planning/lantern/items/dropped-cut" && !init?.method)
      return Response.json(dropped ? droppedCut : { ...droppedCut, state: "open", version: 31 });
    if (path === "/api/engine/planning/lantern/item-cards") {
      const response = await fake.fetcher(url, init);
      const items = (await response.json()) as unknown[];
      return Response.json([
        ...items,
        dropped
          ? { ...droppedCut, preview: droppedCut.body }
          : {
              ...droppedCut,
              preview: droppedCut.body,
              state: "open",
              disposition: undefined,
              reason: null,
              version: 31,
            },
      ]);
    }
    return fake.fetcher(url, init);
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
  // The promoted papercuts' task is loaded and finished, so they read in Closed only.
  const finishedTask = rustTaskCard("finished", "done", "finished", "example/lantern");
  client.setQueryData(["rust-board", "list"], [finishedTask]);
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
            ...rustSurfaceProps(client, async () => Response.json([finishedTask])),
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
  const press = async (label: string | RegExp) => {
    await waitFor(() => Boolean(ui.query(label)), 4000, String(label)).catch((error) => {
      throw new Error(`${String(error)}; board text: ${ui.text()}`);
    });
    ui.press(label);
  };
  await press(/^Papercuts, /);
  assert.equal(
    ui.query(/^Papercut: Fixed,/),
    undefined,
    "closed items stay out of the default list",
  );
  await press(/^Filter papercuts by state, /);
  await press("Filter papercuts by state: Closed");
  await waitFor(
    () => ui.all(/^Papercut: Fixed, Status: Promoted$/).length === 2,
    4000,
    "each project's promoted papercut",
  );
  assert.equal(ui.all(/^Papercut: /).length, 3);
  // The project selection scopes the Closed rows and their count like the open cards.
  await press("Projects, All projects");
  await press(/^Project Lantern,/);
  await waitFor(
    () => ui.all(/^Papercut: /).length === 2 && ui.text().includes("2 items"),
    4000,
    "Lantern's closed papercuts only",
  );
  assert.equal(ui.all(/^Papercut: Fixed, Status: Promoted$/).length, 1);
  await press("Projects, Lantern");
  await press("Clear project selection");
  await waitFor(() => ui.all(/^Papercut: /).length === 3, 4000, "every project again");
  // The newest closed item leads the list.
  assert.match(
    String(ui.all(/^Papercut: /)[0]?.props.accessibilityLabel),
    /^Papercut: Dropped cut, Status: Dropped · completed$/,
  );
  const promoted = ui.all(/^Papercut: Fixed, Status: Promoted$/)[0];
  assert.ok(promoted);
  promoted.props.onPress();
  await waitFor(() => Boolean(ui.query("State: Promoted")), 4000, "promoted detail");
  assert.ok(ui.query("Open task finished"), "the linked task card");
  await press("Papercut: Dropped cut, Status: Dropped · completed");
  await waitFor(() => Boolean(ui.query("State: Dropped · completed")), 4000, "dropped detail");
  assert.match(ui.text(), /Fixed elsewhere\./);
  await press("Reopen papercut");
  await waitFor(() => Boolean(ui.query("State: Open")), 4000, "reopened");
  assert.deepEqual(reopened, [JSON.stringify({ version: 30 })]);
  await waitFor(
    () => !ui.query(/^Papercut: Dropped cut, Status: Dropped/),
    4000,
    "the reopened item leaves the Closed list",
  );
});

void test("2031 Rust item and task wire shapes join into a dispatched card only while its task is live", async () => {
  const fake = engine();
  let livePhase: "working" | "done" = "working";
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    if (path === "/api/engine/tasks") {
      return Response.json([
        {
          ...rustTaskCard("task-live", livePhase, "lantern#2019", "example/lantern"),
          number: 2019,
        },
        { ...rustTaskCard("task-done", "done", "lantern#2020", "example/lantern"), number: 2020 },
      ]);
    }
    if (path === "/api/engine/planning/lantern/item-cards") {
      return Response.json([
        {
          id: "open-1",
          kind: "lead",
          author: "planner",
          title: "Open idea",
          preview: "An open idea",
          lanes: [],
          state: "open",
          version: 1,
          createdAtMs: 10,
          updatedAtMs: 10,
        },
        {
          id: "cut-live",
          kind: "papercut",
          author: "planner",
          title: "Live cut",
          preview: "Being fixed",
          lanes: [],
          state: "promoted",
          taskId: "task-live",
          version: 4,
          createdAtMs: 20,
          updatedAtMs: 200,
        },
        {
          id: "cut-done",
          kind: "papercut",
          author: "planner",
          title: "Done cut",
          preview: "Fixed",
          lanes: [],
          state: "promoted",
          taskId: "task-done",
          version: 5,
          createdAtMs: 30,
          updatedAtMs: 300,
        },
      ]);
    }
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const lanternCards = async () =>
    (await adapter.rpc(contract_leadBoard, {})).cards.filter(
      (card) => card.projectKey === "lantern",
    );
  // The adapter stamps each promoted item's task id; the board joins live facts.
  assert.deepEqual(
    (await lanternCards()).map((card) => [card.id, card.state, card.promotedTaskId]),
    [
      ["open-1", "open", null],
      ["cut-live", "promoted", "task-live"],
      ["cut-done", "promoted", "task-done"],
    ],
  );
  // Failed or still-loading task read: the transport rejects, the board's task
  // data stays undefined, and dispatched items are retained without a task name.
  const failedTransport = createRustBoardTransport(
    async () => new Response("unavailable", { status: 500 }),
  );
  await assert.rejects(failedTransport.list(new AbortController().signal));
  assert.equal(rustTaskFactsById(undefined), null);
  assert.deepEqual(
    (await lanternCards()).flatMap((card) => {
      const lead = withDispatchedTask(card, null);
      return lead ? [[lead.id, lead.dispatchedTask]] : [];
    }),
    [
      ["open-1", null],
      ["cut-live", null],
      ["cut-done", null],
    ],
    "unknown facts retain old promoted items, unstamped",
  );
  const transport = createRustBoardTransport(fetcher);
  // A loaded list that does not carry the task yet (queries refresh independently)
  // retains a just-promoted item unstamped; the observed-finished task still leaves.
  const withoutLive = rustTaskFactsById(
    (await transport.list(new AbortController().signal)).filter(
      (task) => task.identity.id !== "task-live",
    ),
  );
  // The fixture promotions are at 200 and 300 ms; a board read just after them
  // is inside the ten-minute window.
  const justAfter = 1_000;
  assert.deepEqual(
    (await lanternCards()).flatMap((card) => {
      const lead = withDispatchedTask(card, withoutLive, justAfter);
      return lead ? [[lead.id, lead.dispatchedTask]] : [];
    }),
    [
      ["open-1", null],
      ["cut-live", null],
    ],
    "missing from a loaded list retains a just-promoted item unstamped",
  );
  assert.deepEqual(
    (await lanternCards()).flatMap((card) => {
      const lead = withDispatchedTask(card, withoutLive, Date.now());
      return lead ? [lead.id] : [];
    }),
    ["open-1"],
    "an old promotion absent from a loaded list is dropped",
  );
  const joined = async () => {
    const facts = rustTaskFactsById(await transport.list(new AbortController().signal));
    return (await lanternCards()).flatMap((card) => {
      const lead = withDispatchedTask(card, facts);
      return lead ? [lead] : [];
    });
  };
  assert.deepEqual(
    (await joined()).map((card) => [card.id, card.dispatchedTask]),
    [
      ["open-1", null],
      ["cut-live", { reference: "#2019", phaseLabel: "Working" }],
    ],
    "the working task's item joins as a dispatched card; the finished task's item leaves",
  );
  livePhase = "done";
  assert.deepEqual(
    (await joined()).map((card) => card.id),
    ["open-1"],
    "once the task finishes, the dispatched card leaves the default list",
  );
  const closed = (await adapter.rpc(contract_itemClosed, { kind: "papercut" })).filter(
    (item) => item.projectKey === "lantern",
  );
  assert.deepEqual(
    closed.map((item) => [item.id, item.taskId]).sort((a, b) => String(a).localeCompare(String(b))),
    [
      ["cut-done", "task-done"],
      ["cut-live", "task-live"],
    ],
    "Closed carries each promoted item's task id for the board's live-task check",
  );
});

void test("2031 a failed task read keeps dispatched items listed, offers retry, and stamps them on recovery", async (t) => {
  const fake = engine();
  let recovered = false;
  const fetcher: typeof fetch = async (url, init) => {
    if (String(url) === "/api/engine/tasks") {
      if (!recovered)
        return new Response(JSON.stringify({ error: { message: "unavailable" } }), {
          status: 500,
        });
      return Response.json([
        { ...rustTaskCard("finished", "working", "finished", "example/lantern"), number: 2019 },
      ]);
    }
    return fake.fetcher(url, init);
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
            theme: { colors: testColors },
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
  const press = async (label: string | RegExp) => {
    await waitFor(() => Boolean(ui.query(label)), 4000, String(label)).catch(() => {
      throw new Error(`timed out for ${String(label)}; board text: ${ui.text()}`);
    });
    ui.press(label);
  };
  await press(/^Papercuts, /);
  await waitFor(
    () => Boolean(ui.query(/^Papercut: Fixed, Status: Promoted$/)),
    4000,
    "the dispatched row is retained while the task read fails",
  );
  await press(/^Filter papercuts by state, /);
  await press("Filter papercuts by state: Closed");
  await waitFor(
    () => ui.text().includes("Nothing here."),
    4000,
    "Closed stays empty while unknown",
  );
  assert.equal(
    ui.query(/^Papercut: Fixed,/),
    undefined,
    "an unknown task is not presented as closed",
  );
  recovered = true;
  await press("Retry loading engine tasks");
  await press(/^Filter papercuts by state, /);
  await press("Filter papercuts by state: All");
  await waitFor(
    () => Boolean(ui.query(/^Papercut: Fixed, Status: #2019 · Working$/)),
    4000,
    "the recovered task list stamps the dispatched row",
  );
});

void test("the mounted Rust board counts parked leads and papercuts like their All lists", async (t) => {
  const fake = engine();
  const openLead = {
    id: "open-lead",
    kind: "lead",
    author: "Planner",
    title: "Open lead",
    body: "An open idea",
    lanes: [],
    state: "open",
    createdAtMs: 10,
  };
  const items = [
    openLead,
    {
      ...openLead,
      id: "parked-lead",
      title: "Parked lead",
      state: "parked",
      reason: "Later",
    },
    {
      ...openLead,
      id: "open-papercut",
      kind: "papercut",
      title: "Open papercut",
    },
    {
      ...openLead,
      id: "parked-papercut",
      kind: "papercut",
      title: "Parked papercut",
      state: "parked",
      reason: "Later",
    },
  ];
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    if (path === "/api/engine/planning/Orbit_Main/item-cards")
      return Response.json(
        items.map(({ body, ...item }) => ({ ...item, preview: body, version: 1 })),
      );
    if (path === "/api/engine/planning/lantern/item-cards") return Response.json([]);
    return fake.fetcher(url, init);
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
  const press = async (label: string | RegExp) => {
    await waitFor(() => Boolean(ui.query(label)), 4000, String(label));
    ui.press(label);
  };

  await press(/^Leads, 2$/);
  await waitFor(
    () => ui.text().includes("2 items") && Boolean(ui.query(/^Lead: Parked lead,/)),
    4000,
    "All leads and matching menu count",
  );
  assert.ok(ui.query(/^Lead: Open lead,/));
  await press(/^Papercuts, 2$/);
  await waitFor(
    () => ui.text().includes("2 items") && Boolean(ui.query(/^Papercut: Parked papercut,/)),
    4000,
    "All papercuts and matching menu count",
  );
  // A papercut has no area line on the Rust wire: an open one reads Open, a parked one its reason.
  assert.ok(ui.query(/^Papercut: Open papercut, Status: Open$/), "the open papercut's status");
  assert.ok(
    ui.query(/^Papercut: Parked papercut, Status: Parked · Later$/),
    "the parked papercut's status and reason",
  );
});

// The mounted board keeps the previous pairing out of view until the engine confirms the
// narrower session, and recovery from a failed confirmation retries instead of showing it.
async function mountedNarrowerRepairing(
  t: { after(fn: () => void): void },
  fake: ReturnType<typeof engine>,
) {
  fake.setSession({ id: "operator-session", canEditSettings: true });
  const output = join(process.env.TMPDIR!, "repairing-board");
  const bundle = await buildBoardBundle(output);
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1:4319/",
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  let expired = false;
  let stream: { close(): void } | undefined;
  let gate: Promise<void> | null = null;
  let gated = false;
  let failConfirmation = false;
  let confirmations = 0;
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    if (path === "/api/engine/events") {
      if (expired) return Response.json({ error: "expired" }, { status: 401 });
      return new Response(
        new ReadableStream({
          start(controller) {
            let open = true;
            const close = () => {
              if (!open) return;
              open = false;
              controller.close();
            };
            stream = { close };
            controller.enqueue(new TextEncoder().encode("event: refresh\ndata: {}\n\n"));
            init?.signal?.addEventListener("abort", close, { once: true });
          },
        }),
      );
    }
    if (path === "/api/engine/theme") return Response.json({ theme: null });
    if (path === "/api/engine/pair/redeem") {
      expired = false;
      return new Response(null, { status: 204 });
    }
    if (path.endsWith("/session")) {
      confirmations++;
      if (gate) {
        gated = true;
        await gate;
        if (failConfirmation) {
          failConfirmation = false;
          return Response.json({ error: "unavailable" }, { status: 503 });
        }
      }
    }
    return fake.fetcher(input, init);
  };
  Object.assign(dom.window, {
    innerWidth: 1280,
    matchMedia: () => Object.assign(new dom.window.EventTarget(), { matches: true }),
    fetch: fetcher,
    TextDecoder,
    TextEncoder,
    AbortController,
  });
  Object.defineProperty(dom.window, "crypto", { value: webcrypto });
  Object.defineProperty(dom.window.HTMLCanvasElement.prototype, "getContext", {
    value: () => ({ fillStyle: "" }),
  });
  const document = dom.window.document;
  const buttonNamed = (text: string) =>
    [...document.querySelectorAll<HTMLElement>('[role="button"], button')].find(
      (element) => element.textContent?.trim() === text,
    );
  const connecting = () => document.body.textContent?.includes("Connecting to the Nucleus engine");
  dom.window.eval(`(() => { ${bundle} })()`);
  await waitFor(
    () => Boolean(document.querySelector('[aria-label^="Planning,"]')),
    10000,
    "broad board ready",
  );
  document.querySelector<HTMLElement>('[aria-label^="Planning,"]')?.click();
  await waitFor(
    () => Boolean(document.querySelector('[aria-label^="Status for Orbit:"]')),
    10000,
    "broad board shows Orbit",
  );
  assert.ok(document.querySelector('[aria-label^="Status for Lantern:"]'));

  // The engine closes the pairing. The stream's reconnect is refused, and recovery names nucleus ui.
  expired = true;
  stream?.close();
  await waitFor(
    () => Boolean(document.querySelector("[data-live-error]")?.textContent?.includes("nucleus ui")),
    15000,
    "expired link recovery",
  );
  assert.match(document.querySelector("[data-live-error]")?.textContent ?? "", /Run nucleus ui/);
  assert.ok(document.querySelector('[aria-label="Pair this device"]'));

  // A narrower pairing: its first confirmation is held, then fails once before it succeeds.
  fake.setSession({ id: "planner-session", canEditSettings: false });
  const readsBefore = fake.reads.length;
  const input = document.querySelector<HTMLInputElement>('input[placeholder="XXXX-XXXX"]');
  assert.ok(input);
  Object.getOwnPropertyDescriptor(dom.window.HTMLInputElement.prototype, "value")?.set?.call(
    input,
    "K7QM-3XRD",
  );
  input.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
  let release!: () => void;
  gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  failConfirmation = true;
  gated = false;
  buttonNamed("Pair")?.click();
  await waitFor(() => gated, 10000, "narrower session confirmation held");
  assert.ok(connecting(), "the new pairing waits in Connecting");
  assert.equal(document.querySelector('[aria-label^="Status for Orbit:"]'), null);
  assert.equal(document.querySelector('[aria-label^="Status for Lantern:"]'), null);

  gate = null;
  release();
  await waitFor(() => confirmations >= 2, 10000, "confirmation retried after a failure");
  await waitFor(
    () => Boolean(document.querySelector('[aria-label^="Planning,"]')),
    10000,
    "narrower board ready",
  );
  document.querySelector<HTMLElement>('[aria-label^="Planning,"]')?.click();
  await waitFor(
    () => Boolean(document.querySelector('[aria-label^="Status for Lantern:"]')),
    10000,
    "planner board shows Lantern",
  );
  assert.ok(document.querySelector('[aria-label^="Status for Orbit:"]'));
  assert.ok(fake.reads.slice(readsBefore).some((path) => path.includes("/planning/Orbit_Main/")));
}

void test("a project refusal settles lists until the paired session changes, and a planner re-pairing reads every project", async (t) => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  fake.denied.add("lantern");
  const decisions = () => adapter.rpc(contract_decisionList, { status: "open" });
  assert.deepEqual(
    (await decisions()).map(({ id }) => id),
    ["d-Orbit_Main"],
  );
  assert.deepEqual(fake.planningReads(), [
    "GET /planning/Orbit_Main/decisions?pending=true",
    "GET /planning/lantern/decisions?pending=true",
  ]);
  fake.denied.clear();
  assert.equal(await adapter.refreshSession(), false, "the same session reconnects");
  await adapter.rpc(contract_plans, {});
  const leads = await adapter.rpc(contract_leadBoard, {});
  assert.deepEqual(
    leads.cards.map((card) => card.id),
    ["i-Orbit_Main", "promoted"],
  );
  assert.deepEqual(
    leads.activity?.map(({ id, at, taskIds }) => [id, at, taskIds]),
    [
      ["i-Orbit_Main", new Date(10).toISOString(), []],
      ["promoted", new Date(200).toISOString(), ["finished"]],
    ],
  );
  assert.deepEqual(
    (await decisions()).map(({ id }) => id),
    ["d-Orbit_Main"],
  );
  assert.equal(fake.planningReads().filter((path) => path.includes("/lantern/")).length, 1);
  assert.equal((await adapter.rpc(rustPlanningProjects, {})).canEditSettings, true);
  fake.setSession({
    id: "new-operator-session",
    canEditSettings: false,
  });
  assert.equal(await adapter.refreshSession(), true);
  assert.equal((await adapter.rpc(rustPlanningProjects, {})).canEditSettings, false);
  assert.deepEqual(
    (await decisions()).map(({ id }) => id),
    ["d-Orbit_Main", "d-lantern"],
  );
  // A planner re-pairing replaces the adapter. The new /session wire alone decides what
  // the board, Planning and writes may read; the old pairing's cache plays no part.
  fake.setSession({ id: "planner-session-2", canEditSettings: false });
  const readsBefore = fake.reads.length;
  const narrow = createRustAdapter(createRustApi(fake.fetcher));
  const board = await narrow.rpc(contract_uiSnapshot, {});
  assert.ok(!("unchanged" in board));
  assert.deepEqual(
    board.projects.map((project) => project.name),
    ["Orbit", "Lantern"],
  );
  assert.equal(board.canEditSettings, false);
  assert.deepEqual(
    (await narrow.rpc(contract_plans, {})).map((plan) => plan.project),
    [projectKey("Orbit_Main"), "lantern"],
  );
  assert.equal((await narrow.rpc(rustPlanningProjects, {})).canEditSettings, false);
  assert.ok(fake.reads.slice(readsBefore).includes("GET /session"));
  assert.ok(fake.reads.slice(readsBefore).some((path) => path.includes("/planning/Orbit_Main/")));
  await mountedNarrowerRepairing(t, fake);
});
