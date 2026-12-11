import { uiSnapshot as contract_uiSnapshot } from "../shared/board-contracts";
import {
  queueControl as contract_queueControl,
  stopThreads as contract_stopThreads,
  configureProfile as contract_configureProfile,
} from "../shared/board-contracts";
import {
  decisionGet as contract_decisionGet,
  decisionAnswer as contract_decisionAnswer,
} from "../shared/board-contracts";
import {
  laneDocumentEdit as contract_laneDocumentEdit,
  laneDocumentGet as contract_laneDocumentGet,
  laneStatus as contract_laneStatus,
} from "../shared/board-contracts";
import {
  itemGet as contract_itemGet,
  itemAssess as contract_itemAssess,
  itemDrop as contract_itemDrop,
  itemReopen as contract_itemReopen,
  itemEdit as contract_itemEdit,
} from "../shared/board-contracts";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { createRustBoardTransport } from "../client/web/rust-board";
import { rustSurfaceProps } from "./support/rust-surface";
import { rustTaskCard } from "./support/rust-task-card";
import { installNativeStubs, mount } from "./support/render";
import { HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS } from "./support/budgets";
import { waitFor } from "./support/fixtures";
import { createRustApi } from "../client/web/rust-api";
import { createRustAdapter } from "../client/web/rust-adapter";
import { defineRpc } from "../shared/board-contracts";
import type { PoolEntry } from "../shared/schema/settings/pool";
import type { UiQueueState } from "../shared/board-contracts";
import type { Colors } from "../client/design";
import { z } from "zod";
import type { RustLane } from "../client/web/rust-api";
import { engine, projectKey, mountProfilesPanel } from "./support/rust-board-engine";
import { rustProfileUsage } from "../client/rust-contracts";

void test("pause, dispatch hold and stop write the Dispatch mode the scheduler reads", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  await adapter.rpc(contract_queueControl, { dispatchHeld: true });
  assert.equal(fake.mode(), "held");
  await adapter.rpc(contract_queueControl, { paused: true });
  assert.equal(fake.mode(), "paused");
  await adapter.rpc(contract_stopThreads, { caller: "operator (board)" });
  assert.equal(fake.mode(), "stopped");
  const board = await adapter.rpc(contract_uiSnapshot, {});
  assert.ok(!("unchanged" in board) && board.paused);
  await adapter.rpc(contract_queueControl, { paused: false });
  assert.equal(fake.mode(), "running");
  assert.ok(fake.writes.every((write) => write.domain === "dispatch"));
  assert.deepEqual(
    fake.writes.map((write) => write.body.revision),
    ["1", "2", "3", "4"],
  );
});

void test("Dispatch hold is refused while paused or stopped, and nothing is written", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  for (const mode of ["paused", "stopped"]) {
    fake.setDispatch({ mode });
    for (const dispatchHeld of [true, false])
      await assert.rejects(
        adapter.rpc(contract_queueControl, { dispatchHeld }),
        /Resume orchestration before changing Dispatch hold/,
      );
    assert.equal(fake.mode(), mode);
  }
  assert.deepEqual(fake.writes, []);
  // Resuming and holding in one request leaves the pause first, so it applies.
  await adapter.rpc(contract_queueControl, { paused: false, dispatchHeld: true });
  assert.equal(fake.mode(), "held");
});

void test("a host outage leaves Pause and Stop usable and says which side is down", async () => {
  installNativeStubs();
  const { BoardHeader } = await import("../client/board/header");
  const h = React.createElement;
  const colors = {
    accent: "#346cf1",
    accentForeground: "#ffffff",
    surface0: "#000000",
    surface1: "#111111",
    surface2: "#1c1c1c",
    border: "#3a3a3a",
    foreground: "#f5f5f5",
    foregroundMuted: "#818181",
    statusSuccess: "#19bc7d",
    statusWarning: "#e8a33d",
    statusDanger: "#ef5b5b",
  } as Colors;
  const fake = engine();
  fake.setHosts(
    { endpoint: "http://127.0.0.1:3773/", credentialRef: "T3" },
    { endpoint: "http://127.0.0.1:3773/", status: "unavailable" },
  );
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const read = async () => {
    const board = await adapter.rpc(contract_uiSnapshot, {});
    assert.ok(!("unchanged" in board));
    return board as UiQueueState;
  };
  const header = (state: UiQueueState, activeWorkers: number | null) =>
    h(PluginRpcProvider, {
      invoke: async () => ({ ok: true }),
      children: h(BoardHeader, {
        c: colors,
        state,
        activeWorkers,
        refetchState: async () => {},
        busy: false,
        act: async () => {},
        error: "",
        onDismissError: () => {},
        readError: null,
        staleRead: null,
        inset: 12,
        settingsOpener: null,
        filter: null,
        children: null,
      }),
    });
  const ui = mount(header(await read(), 0));
  const pill = (label: string) => ui.query(label) !== undefined;
  try {
    assert.ok(pill("T3 Code unavailable"));
    assert.equal(ui.get("Pause and drain").props.disabled, false);
    ui.press("Queue controls menu");
    assert.equal(ui.get("Stop").props.disabled, false);
    assert.equal(ui.get("Dispatch hold").props.disabled, false);

    fake.setDispatch({ mode: "paused" });
    const paused = await read();
    ui.update(header(paused, 0));
    assert.ok(pill("T3 Code unavailable") && pill("Paused"), "both facts show");
    assert.doesNotMatch(ui.text(), /idle|unconfirmed|Draining/);
    assert.equal(ui.get("Dispatch hold").props.disabled, true);
    assert.equal(ui.get("Stop").props.disabled, false);
    ui.update(header(paused, null));
    assert.ok(pill("Paused"), "an unread task list claims no draining");
    ui.update(header(paused, 2));
    assert.ok(pill("Draining · 2 active"));
  } finally {
    ui.update(h("View", null));
  }
});

void test("retired machinery is refused by name instead of guessed", async () => {
  const adapter = createRustAdapter(createRustApi(engine().fetcher));
  const retiredRefreshCatalog = defineRpc({
    name: "queue.refresh",
    input: z.object({}).strict(),
    output: z.object({}).strict(),
  });
  await assert.rejects(adapter.rpc(retiredRefreshCatalog, {}), /is not part of the Rust engine\./);
});

void test("pressing the active capability stop leaves the bracket as it is", async (t) => {
  const fake = engine();
  fake.setProfiles(
    [
      {
        name: "Worker",
        group: "team",
        selection: {
          id: "w",
          provider: "codex",
          model: "m",
          effort: "high",
          capability: "worker",
          weight: "default",
        },
      },
    ],
    [],
  );
  installNativeStubs();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const board = {
    ...(await adapter.rpc(contract_uiSnapshot, {})),
    ...(await adapter.rpc(rustProfileUsage, {})),
  };
  assert.ok(!("unchanged" in board));
  // The engine keeps a stored bracket when a save asks for none, so the
  // client can never confirm an unset one.
  const entry = board.pool.find(({ profileId }) => profileId === "w");
  assert.ok(entry);
  const kept = await adapter.rpc(contract_configureProfile, { ...entry, capability: null });
  assert.equal(kept.entry?.capability, "worker");
  const saves: PoolEntry[] = [];
  const ui = await mountProfilesPanel(t, adapter, board, async (pool) => {
    saves.push(pool);
  });
  ui.press("Edit Worker");
  const active = "Capability slider, Worker";
  await waitFor(() => ui.get(active) !== undefined);
  ui.press("Capability Worker");
  await new Promise<void>((resolve) => {
    setTimeout(resolve, 0);
  });
  assert.equal(saves.length, 0, "pressing the active stop asks for no save");
  assert.equal(ui.get(active).props.accessibilityValue.text, "Worker");
  assert.doesNotMatch(ui.text(), /Not saved/);
  ui.press("Capability Heavyweight");
  await waitFor(() => saves.length === 1);
  assert.equal(saves[0]?.capability, "heavyweight");
});

void test("project-scoped decisions address the selected copy and ambiguous bare IDs refuse", async () => {
  const fake = engine();
  const writes: string[] = [];
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    if (path.endsWith("/shared/answer")) {
      writes.push(path);
      const response = await fake.fetcher(path.replace("/shared/answer", ""), {
        headers: init?.headers,
      });
      const [decision] = await response.json();
      return Response.json({
        ...decision,
        id: "shared",
        answer: {
          optionId: "first",
          note: null,
          author: "operator",
          answeredAtMs: 5,
        },
      });
    }
    const response = await fake.fetcher(url, init);
    if (!path.endsWith("/decisions")) return response;
    const [decision] = await response.json();
    return Response.json([
      { ...decision, id: "shared", question: decision.projectId + " question" },
    ]);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const answer = {
    id: "shared",
    optionId: "first",
    answeredBy: "operator",
    version: 1,
  };
  await assert.rejects(adapter.rpc(contract_decisionGet, { id: "shared" }), /ambiguous/);
  await assert.rejects(adapter.rpc(contract_decisionAnswer, answer), /ambiguous/);
  assert.equal(writes.length, 0);
  assert.equal(
    (await adapter.rpc(contract_decisionGet, { id: "shared", project: "lantern" }))?.question,
    "lantern question",
  );
  await adapter.rpc(contract_decisionAnswer, { ...answer, project: "lantern" });
  assert.deepEqual(writes, ["/api/engine/planning/lantern/decisions/shared/answer"]);
});

void test("the board reads, edits, and closes the selected project's lane when keys collide", async (t) => {
  const lane = (name: string): RustLane => ({
    key: "Delivery_Q4",
    version: 1,
    title: `${name} delivery`,
    aim: `Ship the ${name} change`,
    document: `# ${name} document`,
    status: "open",
  });
  const lanes = {
    Orbit_Main: lane("Orbit"),
    lantern: lane("Lantern"),
    meadow: lane("Meadow"),
  };
  const fake = engine(lanes);
  fake.questions.set("Orbit_Main", "Orbit decision");
  fake.setSession({
    id: "planner-session",
    canEditSettings: false,
  });
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      const response = await fake.fetcher(url, init);
      const path = String(url);
      if (path.endsWith("/settings/projects")) {
        const settings = await response.json();
        settings.settings.value.projects.meadow = {
          name: "Meadow",
          repositories: [],
          archived: false,
        };
        return Response.json(settings);
      }
      const owner = /\/planning\/(\w+)\/item-cards$/.exec(path)?.[1];
      if (owner && response.ok)
        return Response.json([
          {
            id: "shared",
            author: "planner",
            kind: "lead",
            title: owner + " idea",
            preview: "Work to plan",
            state: "open",
            lanes: ["Delivery_Q4"],
            createdAtMs: 10,
            version: 1,
          },
        ]);
      return response;
    }),
  );
  const logStart = fake.reads.length;
  const missing = { key: "Delivery_Q4" };
  await assert.rejects(adapter.rpc(contract_laneDocumentGet, missing as never), /project/);
  await assert.rejects(
    adapter.rpc(contract_laneDocumentEdit, {
      ...missing,
      version: 1,
      text: "Wrong lane",
      author: "fixture",
    } as never),
    /project/,
  );
  await assert.rejects(
    adapter.rpc(contract_laneStatus, { ...missing, status: "done" } as never),
    /project/,
  );
  assert.deepEqual(fake.reads.slice(logStart), []);
  await assert.rejects(
    adapter.rpc(contract_laneDocumentGet, {
      ...missing,
      project: "missing",
    }),
    /no accessible plan/,
  );
  assert.deepEqual(fake.planningReads(), []);

  installNativeStubs();
  const { MainSurface } = await import("../client/queue");
  const { bindBoardShell } = await import("../client/shell");
  const web = await import("../client/web/shell");
  bindBoardShell({ ...web, Icon: () => null });
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const rows = [
    {
      ...rustTaskCard("orbit-live", "queued", "orbit#1", "example/orbit-docs"),
      title: "Orbit work",
      lanes: ["Delivery_Q4"],
    },
    {
      ...rustTaskCard("lantern-live", "working", "lantern#2", "example/lantern"),
      title: "Lantern work",
      attention: "attention",
      wait: "permission",
      lanes: ["Delivery_Q4"],
    },
    {
      ...rustTaskCard("other-lane", "queued", "lantern#3", "example/lantern"),
      title: "Different lane",
      lanes: ["elsewhere"],
    },
    {
      ...rustTaskCard("finished", "done", "lantern#4", "example/lantern"),
      title: "Finished work",
    },
  ];
  const transport = createRustBoardTransport(async () => Response.json(rows));
  client.setQueryData(["rust-board", "list"], await transport.list(new AbortController().signal));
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
            ...rustSurfaceProps(client, transport),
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
        `${String(error)}; board text: ${ui.text()}; calls: ${fake.reads.join(", ")}`,
      );
    });
  };

  ui.press(/^Planning(?:,|$)/);
  await visible("Project row Orbit");
  ui.press("Project row Meadow");
  await visible("Open lane Meadow delivery");
  ui.press("Open lane Meadow delivery");
  await visible("Open lead meadow idea");
  assert.equal(ui.query("Open lead lantern idea"), undefined);
  ui.press("Project row Orbit");
  await visible("Open lane Orbit delivery");
  ui.press("Open lane Orbit delivery");
  await visible("Read full document for Orbit delivery");
  assert.match(ui.text(), /Orbit document/);
  await visible("orbit#1, Orbit work");
  assert.equal(ui.query("lantern#2, Lantern work"), undefined);

  ui.press("Project row Lantern");
  await visible("Open lane Lantern delivery");
  const beforeOpen = fake.reads.length;
  ui.press("Open lane Lantern delivery");
  await visible("Read full document for Lantern delivery");
  assert.match(ui.text(), /Lantern document/);
  assert.doesNotMatch(ui.text(), /Orbit document/);
  assert.deepEqual(
    fake.reads.slice(beforeOpen).filter((path) => path.includes("/planning/")),
    ["GET /planning/lantern/plan", "GET /planning/lantern/history/lane/Delivery_Q4"],
  );

  await visible("lantern#2, Lantern work");
  await visible("Open lead lantern idea");
  assert.equal(ui.query("Open lead meadow idea"), undefined);
  await visible("Live tasks: 1");
  await visible("Need you: 1");
  assert.equal(ui.query("orbit#1, Orbit work"), undefined);
  assert.doesNotMatch(ui.text(), /Different lane|Finished work|Couldn’t load work/);
  ui.press("lantern#2, Lantern work");
  await visible("Task detail");
  assert.match(ui.text(), /lantern#2/);
  assert.match(ui.text(), /Lantern work/);
  const closeTask = ui.query("Close task");
  assert.ok(closeTask);
  closeTask.props.onPress();

  ui.press("Edit the Lantern delivery document");
  await visible("Lane document text");
  assert.equal(ui.get("Lane document text").props.value, "# Lantern document");
  ui.type("Lane document text", "# Unsaved Lantern draft");
  ui.press("Project row Lantern");
  await visible("Open lane Lantern delivery");
  ui.press("Open lane Lantern delivery");
  await visible("Lane document text");
  assert.equal(ui.get("Lane document text").props.value, "# Unsaved Lantern draft");

  ui.press("Project row Orbit");
  await visible("Open lane Orbit delivery");
  ui.press("Open lane Orbit delivery");
  await visible("Read full document for Orbit delivery");
  ui.press("Project row Lantern");
  await visible("Open lane Lantern delivery");
  ui.press("Open lane Lantern delivery");
  await visible("Edit the Lantern delivery document");
  ui.press("Edit the Lantern delivery document");
  await visible("Lane document text");
  assert.equal(ui.get("Lane document text").props.value, "# Lantern document");
  ui.type("Lane document text", "# Revised Lantern document");
  ui.press("Save the Lantern delivery document");
  await waitFor(
    () => ui.text().includes("Revised Lantern document"),
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "the selected lane displays its saved document",
  );
  assert.equal(lanes.lantern.version, 2);

  await assert.rejects(
    adapter.rpc(contract_laneDocumentEdit, {
      ...missing,
      project: "lantern",
      version: 1,
      text: "Stale",
      author: "fixture",
    }),
    /Lane version changed/,
  );
  ui.press("Mark done Lantern delivery");
  assert.match(ui.text(), /1 live task\./);
  ui.type("Closing note", "Landed.");
  ui.press("Mark Lantern delivery done");
  await waitFor(
    () => lanes.lantern.status === "done",
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "Lantern lane closes",
  );
  await visible("Reopen lane Lantern delivery");
  ui.press("Reopen lane Lantern delivery");
  await visible("Mark done Lantern delivery");
  ui.press("Show details for Lantern delivery");
  assert.equal(ui.query("Set lane Delivery_Q4 paused"), undefined);
  ui.press("Set lane Delivery_Q4 abandoned");
  ui.type("Closing note", "Superseded by the release lane.");
  ui.press("Abandon Lantern delivery");
  await waitFor(
    () => lanes.lantern.status === "dropped",
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "Lantern lane dropped",
  );
  ui.press(/^Needs you(?:,|$)/);
  await visible(/^Decision: Orbit decision,/);
  ui.press(/^Decision: Orbit decision,/);
  await visible(/^Use option: First/);
  assert.equal(ui.query("Operator answer"), undefined);
  assert.equal(ui.query("Answer"), undefined);
  assert.equal(ui.get(/^Use option: First/).props.disabled, true);
  assert.equal(
    fake.reads.some((path) => /POST .*\/decisions\/.*\/answer/.test(path)),
    false,
  );

  const nativeCases = JSON.parse(readFileSync("test/fixtures/lane-dispositions.json", "utf8"));
  assert.deepEqual(fake.dispositions, nativeCases);
  assert.deepEqual(lanes.Orbit_Main, lane("Orbit"));
  assert.equal(lanes.lantern.document, "# Revised Lantern document");
  assert.equal(lanes.lantern.version, 2);
  assert.deepEqual(
    fake.reads.filter((path) => /^(PUT|POST) \/planning\//.test(path)),
    [
      "PUT /planning/lantern/lanes/Delivery_Q4",
      "PUT /planning/lantern/lanes/Delivery_Q4",
      "POST /planning/lantern/lanes/Delivery_Q4/status",
      "POST /planning/lantern/lanes/Delivery_Q4/status",
      "POST /planning/lantern/lanes/Delivery_Q4/status",
    ],
  );
});

void test("item assessment sends the version seen to the selected project", async () => {
  const fake = engine();
  const sent: unknown[] = [];
  const fetcher: typeof fetch = async (input, init) => {
    if (String(input) !== "/api/engine/planning/Orbit_Main/items/i-Orbit_Main/assess")
      return fake.fetcher(input, init);
    assert.equal(init?.method, "POST");
    sent.push(JSON.parse(String(init.body)));
    return Response.json({
      id: "i-Orbit_Main",
      title: "Orbit item",
      kind: "lead",
      author: "planner",
      state: "open",
      body: "Assess this",
      lanes: [],
      version: 2,
      createdAtMs: 10,
    });
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const detail = await adapter.rpc(contract_itemAssess, {
    id: "i-Orbit_Main",
    project: projectKey("Orbit_Main"),
    version: 1,
  });
  assert.equal(detail.id, "i-Orbit_Main");
  assert.deepEqual(sent, [{ version: 1 }]);
});

void test("the selected item's project scopes detail, drop, reopen and assessment", async () => {
  const fake = engine();
  const writes: Array<{ path: string; body: unknown }> = [];
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    const match = /\/planning\/([^/]+)\/items\/shared(?:\/(drop|reopen|assess))?$/.exec(path);
    if (!match) return fake.fetcher(url, init);
    const item = {
      id: "shared",
      title: match[1] + " item",
      kind: "papercut",
      author: "planner",
      state: "open",
      body: "Repair this",
      lanes: [],
      version: 1,
      createdAtMs: 10,
    };
    if (!match[2]) return Response.json(item);
    writes.push({ path, body: JSON.parse(String(init?.body)) });
    if (match[2] === "reopen" || match[2] === "assess")
      return Response.json({ ...item, version: 9 });
    return Response.json({ ...item, state: "dropped" });
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const id = "shared",
    project = "lantern";
  await assert.rejects(adapter.rpc(contract_itemGet, { id }), /ambiguous/);
  assert.equal(writes.length, 0);
  const detail = await adapter.rpc(contract_itemGet, { project, id });
  assert.equal(detail.title, "lantern item");
  assert.equal(detail.projectKey, "lantern");
  assert.deepEqual(detail.repositories, [{ origin: "example/lantern", bound: false }]);
  await adapter.rpc(contract_itemDrop, {
    project,
    id,
    disposition: "completed",
    note: "Resolved",
    version: 1,
  });
  await adapter.rpc(contract_itemReopen, { project, id, version: 1 });
  await adapter.rpc(contract_itemAssess, { project, id, version: 1 });
  assert.deepEqual(writes, [
    {
      path: "/api/engine/planning/lantern/items/shared/drop",
      body: { reason: "Resolved", disposition: "completed", version: 1 },
    },
    {
      path: "/api/engine/planning/lantern/items/shared/reopen",
      body: { version: 1 },
    },
    {
      path: "/api/engine/planning/lantern/items/shared/assess",
      body: { version: 1 },
    },
  ]);
});

void test("item editing refuses ambiguous and out-of-scope records before a write", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  await assert.rejects(adapter.rpc(contract_itemGet, { id: "promoted" }), /ambiguous/);
  fake.denied.add("lantern");
  await adapter.refreshSession();
  const scoped = await adapter.rpc(contract_itemGet, { id: "promoted" });
  assert.equal(scoped.projectKey, projectKey("Orbit_Main"));
  await assert.rejects(
    adapter.rpc(contract_itemEdit, {
      id: scoped.id,
      project: "lantern",
      version: scoped.version,
      title: "Wrong project",
      body: "Body",
    }),
    /accessible projects/,
  );
  assert.deepEqual(
    fake.reads.filter((path) => path.startsWith("PUT /planning/")),
    [],
  );
});
