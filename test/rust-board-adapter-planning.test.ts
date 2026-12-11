import { uiSnapshot as contract_uiSnapshot } from "../shared/board-contracts";
import { workStorage as contract_workStorage } from "../shared/board-contracts";
import { projectSettings as contract_projectSettings } from "../shared/board-contracts";
import { plans as contract_plans, planSet as contract_planSet } from "../shared/board-contracts";
import { projects as contract_projects } from "../shared/board-contracts";
import { leadBoard as contract_leadBoard } from "../shared/board-contracts";
import {
  itemClosed as contract_itemClosed,
  itemGet as contract_itemGet,
} from "../shared/board-contracts";
import { decisionList as contract_decisionList } from "../shared/board-contracts";
import {
  laneDocumentEdit as contract_laneDocumentEdit,
  laneDocumentGet as contract_laneDocumentGet,
} from "../shared/board-contracts";
import { projectMerge as contract_projectMerge } from "../shared/board-contracts";
import { planEntriesSchema as contract_planEntriesSchema } from "../shared/schema/plans";
import type { PlanningPlanSnapshot as contract_PlanningPlanSnapshot } from "../shared/schema/plans";
import { join } from "node:path";
import { webcrypto } from "node:crypto";
import { JSDOM } from "jsdom";
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createRustBoardTransport } from "../client/web/rust-board";
import { rustSurfaceProps } from "./support/rust-surface";
import { installNativeStubs, mount } from "./support/render";
import { waitFor } from "./support/fixtures";
import { createRustApi } from "../client/web/rust-api";
import { createRustAdapter } from "../client/web/rust-adapter";
import { listenForPlanningIssues, listenForPlanningProgress } from "../client/web/rust-planning";
import { rustProjectArchive } from "../client/rust-contracts";
import { z } from "zod";
import type { RustLane } from "../client/web/rust-api";
import { engine, projectKey, buildBoardBundle } from "./support/rust-board-engine";
import { planningEngine } from "./support/rust-planning-engine";

void test("card and Closed reads stay bounded while detail reads one full item through project scope", async () => {
  const fake = planningEngine();
  const body = "x".repeat(279) + "😀" + "secret tail";
  const open = {
    id: "open",
    kind: "lead" as const,
    author: "planner",
    title: "Open",
    body,
    lanes: [],
    state: "open" as const,
  };
  fake.seed("nucleus", open, { actor: "planner", atMs: 10 });
  fake.seed(
    "nucleus",
    { ...open, id: "closed", state: "dropped", disposition: "completed", reason: null },
    { actor: "planner", atMs: 20 },
  );
  const reads: string[] = [];
  const fetcher: typeof fetch = async (url, init) => {
    reads.push(`${init?.method ?? "GET"} ${String(url)}`);
    if (String(url).includes("/planning/alder/"))
      return Response.json({ error: "forbidden" }, { status: 403 });
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const cards = await adapter.rpc(contract_leadBoard, {});
  assert.equal(cards.cards.find((card) => card.id === "open")?.preview, "x".repeat(279));
  const closed = await adapter.rpc(contract_itemClosed, { kind: "lead" });
  assert.equal(closed.find((entry) => entry.id === "closed")?.disposition, "completed");
  const detail = await adapter.rpc(contract_itemGet, {
    project: projectKey("nucleus"),
    id: "open",
  });
  assert.equal(detail.body, body);
  assert.ok(reads.some((path) => path.endsWith("/planning/nucleus/item-cards")));
  assert.ok(reads.some((path) => path.endsWith("/planning/nucleus/items/open")));
  assert.ok(!reads.some((path) => path.endsWith("/planning/nucleus/items")));
  await assert.rejects(
    adapter.rpc(contract_itemGet, { project: projectKey("alder"), id: "open" }),
    /accessible projects/,
  );
});

void test("board and Planning reads finish without Storage, even when its inventory is slow or down", async () => {
  const fake = engine();
  let storageRequests = 0;
  let storageMode: "slow" | "down" = "slow";
  let releaseSlowStorage: (() => void) | undefined;
  const fetcher: typeof fetch = async (url, init) => {
    if (!String(url).endsWith("/settings/storage")) return fake.fetcher(url, init);
    storageRequests++;
    if (storageMode === "down") {
      return new Response(JSON.stringify({ error: { message: "backup scan failed" } }), {
        status: 503,
      });
    }
    await new Promise<void>((resolve) => {
      releaseSlowStorage = resolve;
    });
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const waitedForStorage = Symbol("waited");
  const finishes = async <T>(read: Promise<T>) => {
    const outcome = await Promise.race([
      read,
      new Promise<typeof waitedForStorage>((resolve) =>
        setTimeout(() => resolve(waitedForStorage), 2000),
      ),
    ]);
    assert.notEqual(outcome, waitedForStorage, "the read waited for Storage");
    return outcome as T;
  };
  try {
    for (const mode of ["slow", "down"] as const) {
      storageMode = mode;
      const board = await finishes(adapter.rpc(contract_uiSnapshot, {}));
      assert.ok(!("unchanged" in board));
      assert.equal(board.projects.length, 2, `board renders with Storage ${mode}`);
      await finishes(adapter.rpc(contract_plans, {}));
      await finishes(adapter.rpc(contract_projectSettings, {}));
    }
    assert.equal(storageRequests, 0, "board and Planning never request Storage");
    assert.ok(!fake.reads.includes("GET /settings/storage"));

    storageMode = "down";
    await assert.rejects(
      adapter.rpc(contract_workStorage, {}),
      "the Storage screen reports its own failure",
    );
    assert.equal(storageRequests, 1, "the Storage screen is the only reader");
  } finally {
    releaseSlowStorage?.();
  }
});

void test("Planning discovers and edits through Projects while other settings fail or stall", async () => {
  const lane: RustLane = {
    key: "delivery",
    version: 1,
    title: "Delivery",
    aim: "Ship",
    document: "Before",
    status: "open",
  };
  const fake = engine({ Orbit_Main: lane });
  fake.setSession({ id: "planner-session", canEditSettings: false });
  const blocked: string[] = [];
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    if (/\/settings\/(profiles|dispatch|hosts|storage)$/.test(path)) {
      blocked.push(path);
      return new Response("unavailable", { status: 503 });
    }
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const projects = await adapter.rpc(contract_projects, {});
  assert.deepEqual(
    projects.map((p) => p.name),
    ["Orbit", "Lantern"],
  );
  const plans = await adapter.rpc(contract_plans, {});
  assert.deepEqual(
    plans.map((p) => p.project),
    [projectKey("Orbit_Main"), "lantern"],
  );
  assert.equal((await adapter.rpc(contract_leadBoard, {})).cards[0]?.title, "An idea");
  assert.equal((await adapter.rpc(contract_decisionList, { status: "open" })).length, 2);
  await adapter.rpc(contract_laneDocumentEdit, {
    project: projectKey("Orbit_Main"),
    key: "delivery",
    version: 1,
    text: "After",
    author: "fixture",
  });
  assert.equal(lane.document, "After");
  assert.equal(blocked.length, 0);
  assert.ok(fake.reads.includes("PUT /planning/Orbit_Main/lanes/delivery"));
  await assert.rejects(adapter.rpc(contract_uiSnapshot, {}));
  assert.ok(blocked.some((path) => path.endsWith("/settings/profiles")));
});

void test("a stalled board snapshot cannot hold Planning reads and writes", async () => {
  const lane: RustLane = {
    key: "delivery",
    version: 1,
    title: "Delivery",
    aim: "Ship",
    document: "Before",
    status: "open",
  };
  const fake = engine({ Orbit_Main: lane });
  const pending: Array<() => void> = [];
  const requests: string[] = [];
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      const path = String(url);
      requests.push(`${init?.method ?? "GET"} ${path}`);
      if (/\/settings\/(profiles|dispatch|hosts|storage)$/.test(path))
        await new Promise<void>((resolve) => pending.push(resolve));
      return fake.fetcher(url, init);
    }),
  );
  const snapshot = adapter.rpc(contract_uiSnapshot, {});
  try {
    await waitFor(() => pending.length === 3, 2000, "stalled Settings requests");
    const before = requests.length;
    const outcome = await Promise.race([
      (async () => {
        await adapter.rpc(contract_plans, {});
        await adapter.rpc(contract_laneDocumentEdit, {
          project: projectKey("Orbit_Main"),
          key: "delivery",
          version: 1,
          text: "After",
          author: "fixture",
        });
        return "complete";
      })(),
      new Promise<string>((resolve) => setTimeout(() => resolve("stalled"), 2000)),
    ]);
    assert.equal(outcome, "complete");
    assert.equal(lane.document, "After");
    assert.ok(
      !requests
        .slice(before)
        .some((path) => /\/settings\/(profiles|dispatch|hosts|storage)$/.test(path)),
    );
  } finally {
    pending.forEach((release) => release());
    await snapshot;
  }
});

for (const mode of ["failed", "stalled"] as const)
  void test(`Planning selector renames and archives with Settings ${mode}`, async (t) => {
    const fake = engine();
    const blocked: string[] = [];
    const releases: Array<() => void> = [];
    const adapter = createRustAdapter(
      createRustApi(async (url, init) => {
        const path = String(url);
        if (/\/settings\/(profiles|dispatch|hosts|storage)$/.test(path)) {
          blocked.push(path);
          if (mode === "stalled") await new Promise<void>((resolve) => releases.push(resolve));
          return new Response("unavailable", { status: 503 });
        }
        return fake.fetcher(url, init);
      }),
    );
    installNativeStubs();
    const { MainSurface } = await import("../client/queue");
    const { bindBoardShell } = await import("../client/shell");
    const web = await import("../client/web/shell");
    bindBoardShell({ ...web, Icon: () => null });
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const h = React.createElement;
    const boardTransport = createRustBoardTransport(async () => Response.json([]));
    const ui = mount(
      h(QueryClientProvider, {
        client,
        children: h(web.WebContext.Provider, {
          value: { transport: adapter, settings: false },
          children: h(MainSurface, {
            theme: { colors: new Proxy({}, { get: () => "#123" }) as never },
            layout: { compact: false },
            ...rustSurfaceProps(client, boardTransport),
          }),
        }),
      }),
    );
    t.after(() => {
      releases.forEach((release) => release());
      ui.update(h(React.Fragment));
      client.clear();
      installNativeStubs();
    });
    await waitFor(() => blocked.length === 3, 4000, "failed initial board snapshot");
    ui.press(/^Planning/);
    await waitFor(() => Boolean(ui.query("Project row Orbit")), 4000, "Planning projects");
    const before = blocked.length;
    ui.press("Projects, All projects");
    ui.press("Project actions for Orbit");
    assert.ok(ui.query("Archive Orbit"));
    assert.ok(ui.query("Remove Orbit from Nucleus"));
    ui.press("Rename Orbit");
    ui.type("Name for Orbit", "Orbit renamed");
    ui.press("Save name for Orbit");
    await waitFor(
      () => Boolean(ui.query("Project actions for Orbit renamed")),
      4000,
      "renamed project",
    );
    ui.press("Project actions for Orbit renamed");
    ui.press("Archive Orbit renamed");
    await waitFor(() => !ui.query("Project row Orbit renamed"), 4000, "archived project hidden");
    assert.equal(blocked.length, before, "selector writes do not fetch unrelated Settings");
    assert.deepEqual(
      (await adapter.rpc(contract_projects, {})).map((p) => p.name),
      ["Lantern"],
    );
    assert.deepEqual(
      (await adapter.rpc(contract_plans, {})).map((p) => p.project),
      ["lantern"],
    );
  });

void test("project keys round-trip independent of the registry, including the encoding prefix", async () => {
  const ids = ["orbit", "p-orbit-main", "Orbit_Main", "orbit.main", "rust-id-41", "A", "9", "_"];
  const fake = engine();
  const archivedIds: string[] = [];
  const putProjectsBody = z.object({
    value: z.object({
      projects: z.record(z.string(), z.object({ archived: z.boolean().optional() }).loose()),
    }),
  });
  let customProjects: z.infer<typeof putProjectsBody>["value"]["projects"] | undefined;
  const fetcher: typeof fetch = async (url, init) => {
    if (String(url).endsWith("/settings/projects") && init?.method === "PUT") {
      const body = putProjectsBody.parse(JSON.parse(String(init.body)));
      for (const [id, project] of Object.entries(body.value.projects)) {
        if (project.archived && !archivedIds.includes(id)) archivedIds.push(id);
      }
      customProjects = body.value.projects;
      return Response.json({
        settings: {
          revision: "roundtrip-2",
          configured: true,
          value: body.value,
        },
        resolvedPlanners: {},
      });
    }
    const response = await fake.fetcher(url, init);
    if (String(url).endsWith("/settings/projects") && (!init?.method || init.method === "GET")) {
      const settings = await response.json();
      if (!customProjects) {
        const template = settings.settings.value.projects.lantern;
        customProjects = Object.fromEntries(
          ids.map((id, index) => [
            id,
            {
              ...template,
              archived: false,
              name: `Project ${index}`,
              repositories: [
                {
                  ...template.repositories[0],
                  origin: `example/repo-${index}`,
                  path: `/tmp/repo-${index}`,
                },
              ],
            },
          ]),
        );
      }
      settings.settings.value.projects = customProjects;
      return Response.json(settings);
    }
    return response;
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const listed = await adapter.rpc(contract_projects, {});
  const keys = listed.map((item) => item.key);
  assert.equal(new Set(keys).size, ids.length);
  assert.ok(keys.includes("p-orbit-main"));
  for (const key of keys) {
    await adapter.rpc(rustProjectArchive, { project: key, archived: true });
  }
  assert.deepEqual([...archivedIds].sort(), [...ids].sort());
});

void test("a stored Rust plan note survives the aggregate board read in full", async () => {
  const fake = engine();
  // Serialized from the store's PlanLane with a note longer than 200 characters.
  const step = {
    key: "delivery",
    horizon: "now",
    doneWhen: "",
    statusNote:
      "The intake is open for the next group. Reviewers have checked the first delivery and recorded the remaining dependencies. The project will keep the current order while the last two submissions are reviewed, and the planner will update this note when they are ready.",
  };
  const fetcher: typeof fetch = async (url, init) => {
    const response = await fake.fetcher(url, init);
    if (!String(url).endsWith("/planning/lantern/plan")) return response;
    const plan = await response.json();
    return Response.json({ ...plan, lanes: [step] });
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const plans = await adapter.rpc(contract_plans, {});
  assert.equal(plans.length, 2);
  const plan = plans.find((row) => row.project === "lantern");
  assert.equal(plan?.savedEntries?.[0]?.note, step.statusNote);
});

void test("Rust projections keep saved membership and show finished lane metadata", async () => {
  const fake = engine();
  const step = { key: "delivery", horizon: "now", doneWhen: "Shipped", statusNote: "Saved note" };
  const fetcher: typeof fetch = async (url, init) => {
    const response = await fake.fetcher(url, init);
    if (!String(url).endsWith("/planning/lantern/plan")) return response;
    const current = await response.json();
    return Response.json({
      ...current,
      lanes: [step],
      activeLanes: [],
      finishedLanes: [{ ...step, status: "abandoned", closedAtMs: 1000 }],
      documents: [{ ...current.documents[0], status: "dropped", note: "Superseded" }],
      idle: true,
    });
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const plan = (await adapter.rpc(contract_plans, {})).find((row) => row.project === "lantern");
  assert.deepEqual(plan?.entries, []);
  assert.deepEqual(plan?.savedEntries, [
    { lane: "delivery", horizon: "now", doneWhen: "Shipped", note: "Saved note" },
  ]);
  assert.deepEqual(plan?.done, [
    {
      lane: "delivery",
      horizon: "now",
      doneWhen: "Shipped",
      note: "Saved note",
      status: "abandoned",
      closedAt: "1970-01-01T00:00:01.000Z",
    },
  ]);
  assert.equal(plan?.laneViews?.[0]?.note, "Superseded");
});

void test("an older completion criterion stays readable and can be corrected", async () => {
  const fake = engine();
  const doneWhen = "first line\n" + "📦".repeat(150);
  const fetcher: typeof fetch = async (url, init) => {
    const response = await fake.fetcher(url, init);
    if (!String(url).endsWith("/planning/lantern/plan")) return response;
    const plan = await response.json();
    return Response.json({ ...plan, lanes: [{ ...plan.lanes[0], doneWhen }] });
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const plans = await adapter.rpc(contract_plans, {});
  assert.equal(plans.length, 2);
  const entry = plans.find((row) => row.project === "lantern")?.savedEntries?.[0];
  assert.equal(entry?.doneWhen, doneWhen);
  assert.equal(contract_planEntriesSchema.safeParse([entry]).success, false);
  assert.equal(
    contract_planEntriesSchema.safeParse([{ ...entry, doneWhen: "Shipped" }]).success,
    true,
  );
});

void test("an unavailable project leaves the other project readable and clears its diagnostic on recovery", async () => {
  const fake = engine();
  let status = 500;
  const fetcher: typeof fetch = (url, init) => {
    if (status && String(url).endsWith("/planning/lantern/plan"))
      return Promise.resolve(Response.json({ error: "could not read plan" }, { status }));
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const notices = new Map<string, string[]>();
  listenForPlanningIssues(adapter.rust, (key, issues) => notices.set(key, issues));
  assert.deepEqual(
    (await adapter.rpc(contract_plans, {})).map((plan) => plan.project),
    [projectKey("Orbit_Main")],
  );
  assert.match(notices.get("Plans")?.join() ?? "", /lantern Plans:.*could not read plan/);
  status = 0;
  assert.equal((await adapter.rpc(contract_plans, {})).length, 2);
  assert.deepEqual(notices.get("Plans"), []);
  status = 401;
  await assert.rejects(adapter.rpc(contract_plans, {}));
});

void test("older failed plan reads cannot replace recovered project state", async () => {
  const fake = engine();
  let release: (() => void) | undefined;
  let first = true;
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      if (String(url).endsWith("/planning/lantern/plan") && first) {
        first = false;
        await new Promise<void>((resolve) => {
          release = resolve;
        });
        return Response.json({ lanes: "malformed" });
      }
      return fake.fetcher(url, init);
    }),
  );
  let failures: Record<string, string> = {};
  listenForPlanningIssues(adapter.rust, (collection, _issues, projects) => {
    if (collection === "Plans") failures = projects;
  });
  const older = adapter.rpc(contract_plans, {});
  await waitFor(() => Boolean(release), 4000, "first plan read");
  await adapter.rpc(contract_plans, {});
  release?.();
  await older;
  assert.deepEqual(failures, {});
});

void test("Planning rows show a project read failure and recover through retry", async (t) => {
  const fake = engine();
  let mode: "pending" | "failed" | "healthy" = "pending";
  let release: (() => void) | undefined;
  const paths: string[] = [];
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      const path = String(url);
      paths.push(path);
      if (path.endsWith("/planning/lantern/plan")) {
        if (mode === "pending")
          await new Promise<void>((resolve) => {
            release = resolve;
          });
        if (mode !== "healthy")
          return Response.json({ error: "plan unavailable" }, { status: 500 });
      }
      return fake.fetcher(url, init);
    }),
  );
  installNativeStubs();
  const { MainSurface } = await import("../client/queue");
  const { bindBoardShell } = await import("../client/shell");
  const web = await import("../client/web/shell");
  bindBoardShell({ ...web, Icon: () => null });
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const h = React.createElement;
  const boardTransport = createRustBoardTransport(async () => Response.json([]));
  function Harness() {
    const [failedPlans, setFailedPlans] = React.useState<Record<string, string>>({});
    React.useEffect(
      () =>
        listenForPlanningIssues(adapter.rust, (collection, _issues, failures) => {
          if (collection === "Plans") setFailedPlans(failures);
        }),
      [],
    );
    return h(MainSurface, {
      theme: { colors: new Proxy({}, { get: () => "#123" }) as never },
      layout: { compact: false },
      ...rustSurfaceProps(client, boardTransport),
      failedPlans,
    });
  }
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(web.WebContext.Provider, {
        value: { transport: adapter, settings: false },
        children: h(Harness),
      }),
    }),
  );
  t.after(() => {
    release?.();
    ui.update(h(React.Fragment));
    client.clear();
    installNativeStubs();
  });
  ui.press(/^Planning/);
  await waitFor(
    () => Boolean(ui.query("Loading plan for Lantern")) && Boolean(release),
    4000,
    "pending plan",
  );
  paths.length = 0;
  mode = "failed";
  release?.();
  await waitFor(() => Boolean(ui.query("Plan unavailable for Lantern")), 4000, "failed plan");
  await waitFor(() => Boolean(ui.query(/^Status for Orbit:/)), 4000, "healthy plan");
  assert.ok(!ui.query("Plan unavailable for Orbit"));
  mode = "healthy";
  ui.press("Retry plan and lane reads for Lantern");
  await waitFor(() => Boolean(ui.query(/^Status for Lantern:/)), 4000, "recovered plan");
  assert.ok(!ui.query("Plan unavailable for Lantern"));
  assert.ok(!paths.some((path) => /\/settings\/(profiles|dispatch|hosts|storage)$/.test(path)));
});

void test("built board recovers a failed project plan", async (t) => {
  const fake = engine();
  let failed = true;
  const output = join(process.env.TMPDIR!, "planning-read-board");
  const bundle = await buildBoardBundle(output);
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1:4319/",
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    if (path === "/api/engine/events")
      return new Response(
        new ReadableStream({
          start(controller) {
            controller.enqueue(new TextEncoder().encode("event: refresh\ndata: {}\n\n"));
            init?.signal?.addEventListener("abort", () => controller.close(), { once: true });
          },
        }),
      );
    if (path === "/api/engine/theme") return Response.json({ theme: null });
    if (failed && path.endsWith("/planning/lantern/plan"))
      return Response.json({ error: "plan unavailable" }, { status: 500 });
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
  const control = (label: string) =>
    dom.window.document.querySelector<HTMLElement>(`[aria-label="${label}"]`);
  dom.window.eval(`(() => { ${bundle} })()`);
  await waitFor(
    () => Boolean(dom.window.document.querySelector('[aria-label^="Planning,"]')),
    10000,
    "built board ready",
  );
  dom.window.document.querySelector<HTMLElement>('[aria-label^="Planning,"]')?.click();
  await waitFor(
    () => Boolean(control("Plan unavailable for Lantern")),
    10000,
    "built board failure",
  );
  assert.ok(dom.window.document.querySelector('[aria-label^="Status for Orbit:"]'));
  failed = false;
  control("Retry plan and lane reads for Lantern")?.click();
  await waitFor(
    () => Boolean(dom.window.document.querySelector('[aria-label^="Status for Lantern:"]')),
    10000,
    "built board recovery",
  );
});

void test("a failed plan refresh keeps that project's last readable plan, reported as failed, while the other project stays fresh", async () => {
  const fake = engine();
  let mode: "healthy" | "failed" = "healthy";
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      if (String(url).endsWith("/planning/lantern/plan") && mode === "failed")
        return Response.json({ error: "plan unavailable" }, { status: 500 });
      return fake.fetcher(url, init);
    }),
  );
  let failures: Record<string, string> = {};
  listenForPlanningIssues(adapter.rust, (collection, _issues, failed) => {
    if (collection === "Plans") failures = failed;
  });
  const orbit = projectKey("Orbit_Main");
  const plan = <T extends { project: string }>(plans: T[], project: string) =>
    plans.find((entry) => entry.project === project);
  const healthy = await adapter.rpc(contract_plans, {});
  assert.ok(plan(healthy, "lantern")?.laneViews?.length);
  assert.deepEqual(failures, {});

  mode = "failed";
  const stale = await adapter.rpc(contract_plans, {});
  assert.deepEqual(
    plan(stale, "lantern"),
    plan(healthy, "lantern"),
    "the last readable plan is kept as read",
  );
  assert.deepEqual(Object.keys(failures), ["lantern"]);
  assert.match(failures.lantern ?? "", /lantern/);
  assert.deepEqual(plan(stale, orbit), plan(healthy, orbit), "the other project reads fresh");

  mode = "healthy";
  const recovered = await adapter.rpc(contract_plans, {});
  assert.deepEqual(failures, {}, "a fresh read clears the failure");
  assert.deepEqual(plan(recovered, "lantern"), plan(healthy, "lantern"));
});

void test("a project whose first plan read fails has no kept plan to show", async () => {
  const fake = engine();
  const adapter = createRustAdapter(
    createRustApi(async (url, init) =>
      String(url).endsWith("/planning/lantern/plan")
        ? Response.json({ error: "plan unavailable" }, { status: 500 })
        : fake.fetcher(url, init),
    ),
  );
  let failures: Record<string, string> = {};
  listenForPlanningIssues(adapter.rust, (collection, _issues, failed) => {
    if (collection === "Plans") failures = failed;
  });
  const plans = await adapter.rpc(contract_plans, {});
  assert.equal(
    plans.some((plan) => plan.project === "lantern"),
    false,
  );
  assert.deepEqual(Object.keys(failures), ["lantern"]);
});

void test("authorization loss clears the kept plans, so a later failure shows none of the lost pairing's plan", async () => {
  const fake = engine();
  let mode: "healthy" | "expired" | "failed" = "healthy";
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      if (String(url).endsWith("/planning/lantern/plan")) {
        if (mode === "expired") return Response.json({ error: "expired" }, { status: 401 });
        if (mode === "failed") return Response.json({ error: "plan unavailable" }, { status: 500 });
      }
      return fake.fetcher(url, init);
    }),
  );
  const hasLantern = (plans: { project: string }[]) =>
    plans.some((plan) => plan.project === "lantern");
  assert.ok(hasLantern(await adapter.rpc(contract_plans, {})));
  mode = "expired";
  await assert.rejects(adapter.rpc(contract_plans, {}));
  mode = "failed";
  assert.equal(hasLantern(await adapter.rpc(contract_plans, {})), false);
});

void test("an archived project leaves the plans, and its kept plan does not return when it fails", async () => {
  const fake = engine();
  let archived = false;
  let failing = false;
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      const path = String(url);
      if (path.endsWith("/planning/lantern/plan") && failing)
        return Response.json({ error: "plan unavailable" }, { status: 500 });
      if (path.endsWith("/settings/projects") && archived) {
        const settings = await (await fake.fetcher(url, init)).json();
        settings.settings.value.projects.lantern.archived = true;
        return Response.json(settings);
      }
      return fake.fetcher(url, init);
    }),
  );
  const hasLantern = (plans: { project: string }[]) =>
    plans.some((plan) => plan.project === "lantern");
  assert.ok(hasLantern(await adapter.rpc(contract_plans, {})));
  archived = true;
  assert.equal(hasLantern(await adapter.rpc(contract_plans, {})), false);
  archived = false;
  failing = true;
  assert.equal(
    hasLantern(await adapter.rpc(contract_plans, {})),
    false,
    "the archived project's kept plan was dropped",
  );
});

void test("a late plan read cannot replace a newer result for the same project", async () => {
  const fake = engine();
  let mode: "healthy" | "failed" = "healthy";
  let holdNext = false;
  let release: (() => void) | undefined;
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      if (String(url).endsWith("/planning/lantern/plan")) {
        const requested = mode;
        if (holdNext) {
          holdNext = false;
          await new Promise<void>((resolve) => {
            release = resolve;
          });
        }
        if (requested === "failed")
          return Response.json({ error: "plan unavailable" }, { status: 500 });
      }
      return fake.fetcher(url, init);
    }),
  );
  let failures: Record<string, string> = {};
  listenForPlanningIssues(adapter.rust, (collection, _issues, failed) => {
    if (collection === "Plans") failures = failed;
  });
  await adapter.rpc(contract_plans, {});
  holdNext = true;
  const late = adapter.rpc(contract_plans, {});
  await waitFor(() => Boolean(release), 4000, "held plan read");
  mode = "failed";
  const newer = await adapter.rpc(contract_plans, {});
  assert.ok(newer.some((plan) => plan.project === "lantern"));
  assert.deepEqual(Object.keys(failures), ["lantern"]);
  release?.();
  await late;
  assert.deepEqual(
    Object.keys(failures),
    ["lantern"],
    "the late read did not clear the newer failure",
  );
});

void test("built board keeps a project's last plan through a delayed, then failed, refresh, disables its writes, and recovers on retry", async (t) => {
  const fake = engine({
    lantern: {
      key: "delivery",
      version: 1,
      title: "Delivery",
      aim: "Ship the change",
      document: "Fixture Markdown",
      status: "done",
      note: "Landed safely",
    },
  });
  let failing = false;
  let expired = false;
  let hold = false;
  let release: (() => void) | undefined;
  let frames: ReadableStreamDefaultController<Uint8Array> | undefined;
  const output = join(process.env.TMPDIR!, "planning-stale-board");
  const bundle = await buildBoardBundle(output);
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1:4319/",
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    if (path === "/api/engine/events")
      return new Response(
        new ReadableStream({
          start(controller) {
            frames = controller;
            controller.enqueue(new TextEncoder().encode("event: refresh\ndata: {}\n\n"));
            init?.signal?.addEventListener("abort", () => controller.close(), { once: true });
          },
        }),
      );
    if (path === "/api/engine/theme") return Response.json({ theme: null });
    if (path.endsWith("/planning/lantern/plan")) {
      if (hold)
        await new Promise<void>((resolve) => {
          release = resolve;
        });
      if (expired) return Response.json({ error: "expired" }, { status: 401 });
      if (failing) return Response.json({ error: "plan unavailable" }, { status: 500 });
      const response = await fake.fetcher(input, init);
      const plan = await response.json();
      const step = plan.lanes[0];
      const closed = plan.documents[0].status === "done";
      return Response.json({
        ...plan,
        activeLanes: closed ? [] : [step],
        finishedLanes: closed ? [{ ...step, status: "done", closedAtMs: 1790985600000 }] : [],
        idle: closed,
      });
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
  const doc = dom.window.document;
  const control = (label: string) => doc.querySelector<HTMLElement>(`[aria-label="${label}"]`);
  const status = (name: string) => doc.querySelector(`[aria-label^="Status for ${name}:"]`);
  const disabled = (label: string) => {
    const el = control(label);
    return Boolean(
      el && (el.getAttribute("aria-disabled") === "true" || (el as HTMLButtonElement).disabled),
    );
  };
  const planFrame = () =>
    frames?.enqueue(new TextEncoder().encode("event: planning\ndata: {}\n\n"));
  const hasText = (text: string) => doc.body.textContent?.includes(text) ?? false;
  dom.window.eval(`(() => { ${bundle} })()`);
  await waitFor(
    () => Boolean(doc.querySelector('[aria-label^="Planning,"]')),
    10000,
    "built board ready",
  );
  doc.querySelector<HTMLElement>('[aria-label^="Planning,"]')?.click();
  await waitFor(
    () => Boolean(status("Lantern")) && Boolean(status("Orbit")),
    10000,
    "built board plans",
  );
  assert.equal(disabled("Edit Lantern plan"), false);
  await waitFor(() => Boolean(control("Finished lanes, 1")), 10000, "finished lane count");
  control("Finished lanes, 1")?.click();
  await waitFor(
    () => hasText("Landed safely") && hasText("2026-10-03"),
    10000,
    "finished lane details",
  );
  assert.ok(control("Reopen lane Delivery"));

  // A refresh held open shows the last plan and keeps its writes available until it fails.
  hold = true;
  failing = true;
  planFrame();
  await waitFor(() => Boolean(release), 10000, "held refresh");
  assert.ok(status("Lantern"), "the last plan stays on screen while the refresh waits");
  assert.equal(hasText("could not be refreshed"), false);
  hold = false;
  release?.();
  await waitFor(() => hasText("The latest plan could not be refreshed"), 10000, "stale plan");
  assert.ok(status("Lantern"), "the kept plan is still on screen");
  assert.equal(disabled("Edit Lantern plan"), true, "a stale plan takes no edits");
  // Selecting the other project's row shows its own roadmap, whose Edit stays enabled.
  (status("Orbit") as HTMLElement | null)?.click();
  await waitFor(() => Boolean(control("Edit Orbit plan")), 10000, "orbit roadmap");
  assert.equal(disabled("Edit Orbit plan"), false, "the other project stays editable");
  (status("Lantern") as HTMLElement | null)?.click();
  await waitFor(() => Boolean(control("Retry refreshing Lantern plan")), 10000, "lantern roadmap");

  failing = false;
  control("Retry refreshing Lantern plan")?.click();
  await waitFor(
    () => !hasText("The latest plan could not be refreshed"),
    10000,
    "refresh recovered",
  );
  assert.equal(disabled("Edit Lantern plan"), false);
  if (!control("Reopen lane Delivery")) control("Finished lanes, 1")?.click();
  await waitFor(() => Boolean(control("Reopen lane Delivery")), 10000, "reopen available");
  control("Reopen lane Delivery")?.click();
  await waitFor(() => fake.dispositions.length === 1, 10000, "reopen reaches engine");
  planFrame();
  await waitFor(
    () => Boolean(control("Now column")?.textContent?.includes("Delivery")),
    10000,
    "reopened lane returns to plan",
  );
  assert.equal(control("Finished lanes, 1"), null);

  // An expired authorization drops the kept plans with the rest of the lost pairing.
  expired = true;
  planFrame();
  await waitFor(
    () => !status("Lantern") && hasText("Couldn’t load this plan"),
    10000,
    "expired pairing",
  );
  assert.equal(hasText("The latest plan could not be refreshed"), false);
});

void test("a stalled project's plan read does not hold a healthy project back: each plan publishes as its read settles", async () => {
  const fake = engine();
  let hold = false;
  let release: (() => void) | undefined;
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      if (String(url).endsWith("/planning/lantern/plan") && hold)
        await new Promise<void>((resolve) => {
          release = resolve;
        });
      return fake.fetcher(url, init);
    }),
  );
  const settled: string[] = [];
  listenForPlanningProgress(adapter.rust, (event) => {
    if (event.kind === "settle") settled.push(`${event.project}:${event.plan ? "plan" : "none"}`);
  });
  const orbit = projectKey("Orbit_Main");
  hold = true;
  const pending = adapter.rpc(contract_plans, {});
  await waitFor(() => settled.includes(`${orbit}:plan`), 4000, "healthy project settles first");
  assert.equal(settled.includes("lantern:plan"), false, "the stalled project has not settled");
  await waitFor(() => Boolean(release), 4000, "stalled read held");
  release?.();
  const plans = await pending;
  assert.ok(plans.some((plan) => plan.project === "lantern"));
  assert.ok(settled.includes("lantern:plan"));
});

void test("built board shows a healthy project's plan while another project's first plan read is still held, then the held project joins", async (t) => {
  const fake = engine();
  let hold = true;
  let release: (() => void) | undefined;
  let frames: ReadableStreamDefaultController<Uint8Array> | undefined;
  const output = join(process.env.TMPDIR!, "planning-cold-board");
  const bundle = await buildBoardBundle(output);
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1:4319/",
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    if (path === "/api/engine/events")
      return new Response(
        new ReadableStream({
          start(controller) {
            frames = controller;
            controller.enqueue(new TextEncoder().encode("event: refresh\ndata: {}\n\n"));
            init?.signal?.addEventListener("abort", () => controller.close(), { once: true });
          },
        }),
      );
    if (path === "/api/engine/theme") return Response.json({ theme: null });
    if (path.endsWith("/planning/lantern/plan") && hold)
      await new Promise<void>((resolve) => {
        release = resolve;
      });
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
  const doc = dom.window.document;
  const status = (name: string) => doc.querySelector(`[aria-label^="Status for ${name}:"]`);
  dom.window.eval(`(() => { ${bundle} })()`);
  await waitFor(
    () => Boolean(doc.querySelector('[aria-label^="Planning,"]')),
    10000,
    "built board ready",
  );
  doc.querySelector<HTMLElement>('[aria-label^="Planning,"]')?.click();
  await waitFor(() => Boolean(status("Orbit")), 10000, "healthy project while the other is held");
  assert.ok(
    doc.querySelector('[aria-label="Loading plan for Lantern"]'),
    "the held project still reads",
  );
  assert.equal(status("Lantern"), null);
  await waitFor(() => Boolean(release), 10000, "held first read");
  hold = false;
  release?.();
  await waitFor(() => Boolean(status("Lantern")), 10000, "held project joins");
  void frames;
});

void test("Planning preserves native lane titles, aims and closing notes", async () => {
  const title = "a".repeat(201);
  const aim = "a".repeat(2001);
  const note = "n".repeat(4001);
  const lane: RustLane = {
    key: "long",
    version: 1,
    title,
    aim,
    document: "Hello",
    status: "done",
    note,
  };
  const adapter = createRustAdapter(createRustApi(engine({ lantern: lane }).fetcher));
  const plans = await adapter.rpc(contract_plans, {});
  const view = plans.find((plan) => plan.project === "lantern")?.laneViews?.[0];
  assert.deepEqual([view?.title, view?.aim, view?.note], [title, aim, note]);
});

void test("retained items preserve all valid native lane keys", async () => {
  const fake = engine();
  const lanes = Array.from({ length: 33 }, (_, index) => "lane-" + index);
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      const response = await fake.fetcher(url, init);
      if (!String(url).endsWith("/planning/lantern/item-cards")) return response;
      const items = await response.json();
      items[0].lanes = lanes;
      return Response.json(items);
    }),
  );
  const leads = await adapter.rpc(contract_leadBoard, {});
  assert.deepEqual(leads.cards.find((card) => card.projectKey === "lantern")?.lanes, lanes);
});

void test("reassigning the final repository leaves its source project and lanes readable", async () => {
  const lane: RustLane = {
    key: "retained",
    version: 1,
    title: "Retained lane",
    aim: "Ship",
    document: "Roadmap",
    status: "open",
  };
  const fake = engine({ lantern: lane });
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  await adapter.rpc(contract_uiSnapshot, {});
  await adapter.rpc(contract_projectMerge, {
    source: "lantern",
    target: projectKey("Orbit_Main"),
    versions: { source: 1, target: 1 },
    repository: "example/lantern",
    reason: "Move the last repository",
  });
  const fresh = createRustAdapter(createRustApi(fake.fetcher));
  const board = await fresh.rpc(contract_uiSnapshot, {});
  assert.ok(!("unchanged" in board));
  const project = board.projects.find((item) => item.key === "lantern");
  assert.deepEqual(project?.repositories, []);
  assert.equal(project?.primary, null);
  const plans = await fresh.rpc(contract_plans, {});
  const saved = plans.find((plan) => plan.project === "lantern")?.laneViews?.[0];
  assert.deepEqual([saved?.key, saved?.repositories], ["retained", []]);
  assert.equal(
    (
      await fresh.rpc(contract_laneDocumentGet, {
        project: "lantern",
        key: "retained",
      })
    )?.text,
    "Roadmap",
  );
});

void test("built board acknowledges the committed plan independently of refresh and refusal", async (t) => {
  const output = join(process.env.TMPDIR!, "plan-save-board");
  const bundle = await buildBoardBundle(output);
  for (const scenario of [
    "failed refresh",
    "later writer",
    "refused",
    "registry 503",
    "registry held",
  ] as const) {
    const fake = engine();
    const dom = new JSDOM('<!doctype html><div id="root"></div>', {
      url: "http://127.0.0.1:4319/",
      runScripts: "dangerously",
      pretendToBeVisual: true,
    });
    t.after(() => dom.window.close());
    let writes = 0;
    let saved = false;
    let refused = false;
    let release: (() => void) | undefined;
    let releaseRegistry: (() => void) | undefined;
    const initial = {
      version: 1,
      lanes: [{ key: "delivery", horizon: "now", doneWhen: "", statusNote: "In progress" }],
    };
    const committed = {
      version: 2,
      lanes: [{ key: "delivery", horizon: "later", doneWhen: "", statusNote: "In progress" }],
    };
    const documents = [
      {
        key: "delivery",
        version: 1,
        title: "Delivery",
        aim: "Ship the change",
        document: "Fixture Markdown",
        status: "open",
      },
    ];
    const fetcher: typeof fetch = async (input, init) => {
      const path = String(input);
      if (path === "/api/engine/events")
        return new Response(
          new ReadableStream({
            start(controller) {
              controller.enqueue(new TextEncoder().encode("event: refresh\ndata: {}\n\n"));
              init?.signal?.addEventListener("abort", () => controller.close(), { once: true });
            },
          }),
        );
      if (path === "/api/engine/theme") return Response.json({ theme: null });
      if (saved && path === "/api/engine/settings/projects") {
        if (scenario === "registry 503")
          return Response.json({ error: "registry unavailable" }, { status: 503 });
        if (scenario === "registry held")
          await new Promise<void>((resolve) => {
            releaseRegistry = resolve;
          });
      }
      if (path.endsWith("/planning/lantern/plan")) {
        if (init?.method === "PUT") {
          writes++;
          if (scenario === "refused") {
            refused = true;
            return Response.json({ error: "Plan version changed" }, { status: 409 });
          }
          const body = JSON.parse(String(init.body));
          assert.deepEqual(body, { version: 1, lanes: committed.lanes });
          saved = true;
          return Response.json(committed);
        }
        if (refused) return Response.json({ ...initial, version: 3, documents, idle: false });
        if (saved) {
          await new Promise<void>((resolve) => {
            release = resolve;
          });
          if (scenario === "failed refresh")
            return Response.json({ error: "plan unavailable" }, { status: 500 });
          return Response.json({ ...initial, version: 3, documents, idle: false });
        }
        return Response.json({ ...initial, documents, idle: false });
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
    const doc = dom.window.document;
    const control = (label: string) => doc.querySelector<HTMLElement>(`[aria-label="${label}"]`);
    const hasText = (text: string) => doc.body.textContent?.includes(text) ?? false;
    dom.window.eval(`(() => { ${bundle} })()`);
    await waitFor(
      () => Boolean(doc.querySelector('[aria-label^="Planning,"]')),
      10000,
      "board ready",
    );
    doc.querySelector<HTMLElement>('[aria-label^="Planning,"]')?.click();
    await waitFor(() => Boolean(control("Edit Lantern plan")), 10000, "plan ready");
    control("Edit Lantern plan")?.click();
    await waitFor(() => Boolean(control("Move Delivery in Lantern")), 10000, "draft open");
    control("Move Delivery in Lantern")?.click();
    await waitFor(
      () => Boolean(control("Move Delivery to Later in Lantern")),
      10000,
      "move menu open",
    );
    control("Move Delivery to Later in Lantern")?.click();
    await waitFor(
      () => !(control("Save Lantern plan") as HTMLButtonElement | null)?.disabled,
      10000,
      "draft changed",
    );
    control("Save Lantern plan")?.click();
    await waitFor(() => writes === 1, 10000, "PUT sent");
    if (scenario === "refused") {
      await waitFor(
        () => hasText("Version 3 is saved now. Your draft is based on version 1"),
        10000,
        "conflict shown",
      );
      assert.ok(control("Draft plan for Lantern"));
      assert.ok(control("Reapply my changes to Lantern plan"));
      assert.equal(hasText("Saved version 2."), false);
    } else if (scenario === "registry 503" || scenario === "registry held") {
      await waitFor(
        () => hasText("Saved version 2."),
        10000,
        "committed acknowledgment despite registry",
      );
      assert.equal(control("Draft plan for Lantern"), null);
      if (scenario === "registry held") {
        assert.ok(releaseRegistry);
        releaseRegistry();
      }
    } else {
      await waitFor(
        () => Boolean(release) && hasText("Saved version 2."),
        10000,
        "committed acknowledgment while refresh waits",
      );
      assert.ok(control("Later column")?.textContent?.includes("Delivery"));
      release?.();
      if (scenario === "failed refresh") {
        await waitFor(
          () => hasText("The latest plan could not be refreshed"),
          10000,
          "refresh failure shown",
        );
        assert.ok(hasText("Showing version 2."));
      } else {
        await waitFor(
          () => Boolean(control("Now column")?.textContent?.includes("Delivery")),
          10000,
          "later plan shown",
        );
        assert.ok(hasText("Saved version 2."));
      }
    }
    assert.equal(writes, 1, scenario);
    dom.window.close();
  }
});

void test("plan settlement keeps canonical membership separate from finished projection", async () => {
  const fake = engine();
  const active = { key: "active", horizon: "now", doneWhen: "", statusNote: "Active" };
  const closed = { key: "closed", horizon: "next", doneWhen: "Done", statusNote: "Before" };
  const documents = [active, closed].map((lane) => ({
    key: lane.key,
    version: 1,
    title: lane.key,
    aim: "Ship",
    document: "",
    status: lane.key === "closed" ? "done" : "open",
  }));
  let writes = 0;
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      if (String(url).endsWith("/planning/lantern/plan")) {
        if (init?.method === "PUT") {
          writes++;
          const body = JSON.parse(String(init.body));
          return Response.json({ version: 2, lanes: body.lanes });
        }
        return Response.json({
          version: 1,
          lanes: [active, closed],
          documents,
          activeLanes: [active],
          finishedLanes: [{ ...closed, status: "done", closedAtMs: 1000 }],
          idle: false,
        });
      }
      return fake.fetcher(url, init);
    }),
  );
  await adapter.rpc(contract_plans, {});
  const events: Array<{ project?: string; plan?: contract_PlanningPlanSnapshot }> = [];
  const stop = listenForPlanningProgress(adapter.rust, (event) => {
    if (event.kind === "settle") events.push(event);
  });
  const entries = [
    { lane: "closed", horizon: "later" as const, note: "Saved", doneWhen: "Done" },
    { lane: "active", horizon: "now" as const, note: "Active" },
  ];
  const result = await adapter.rpc(contract_planSet, {
    project: "lantern",
    version: 1,
    entries,
    author: "operator",
  });
  await waitFor(
    () => events.some((event) => event.project === "lantern"),
    4000,
    "saved plan published",
  );
  const snapshot = events.find((event) => event.project === "lantern")?.plan;
  assert.equal(result.version, 2);
  assert.deepEqual(result.entries, entries);
  assert.deepEqual(snapshot?.savedEntries, entries);
  assert.deepEqual(snapshot?.entries, [entries[1]]);
  assert.deepEqual(snapshot?.done, [
    { ...entries[0], status: "done", closedAt: "1970-01-01T00:00:01.000Z" },
  ]);
  assert.equal(writes, 1);
  stop();
});

void test("a newer read during a plan write stays displayed while the write acknowledges its own version", async () => {
  const fake = engine();
  const lane = { key: "delivery", horizon: "now", doneWhen: "", statusNote: "In progress" };
  const documents = [
    { key: "delivery", version: 1, title: "Delivery", aim: "Ship", document: "", status: "open" },
  ];
  let version = 1,
    writes = 0;
  let release!: () => void;
  const held = new Promise<void>((resolve) => {
    release = resolve;
  });
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      if (String(url).endsWith("/planning/lantern/plan")) {
        if (init?.method === "PUT") {
          writes++;
          await held;
          return Response.json({ version: 2, lanes: [{ ...lane, horizon: "later" }] });
        }
        return Response.json({
          version,
          lanes: [lane],
          documents,
          activeLanes: [lane],
          finishedLanes: [],
          idle: false,
        });
      }
      return fake.fetcher(url, init);
    }),
  );
  await adapter.rpc(contract_plans, {});
  const events: Array<{ project?: string; plan?: contract_PlanningPlanSnapshot }> = [];
  const stop = listenForPlanningProgress(adapter.rust, (event) => {
    if (event.kind === "settle") events.push(event);
  });
  const write = adapter.rpc(contract_planSet, {
    project: "lantern",
    version: 1,
    entries: [{ lane: "delivery", horizon: "later", note: "In progress" }],
    author: "operator",
  });
  await waitFor(() => writes === 1, 4000, "write held");
  version = 3;
  await adapter.rpc(contract_plans, {});
  release();
  const result = await write;
  assert.equal(result.version, 2);
  await waitFor(
    () => events.filter((event) => event.project === "lantern").length >= 2,
    4000,
    "saved plan publication",
  );
  const snapshot = events.filter((event) => event.project === "lantern").at(-1)?.plan;
  assert.equal(snapshot?.version, 3);
  assert.equal(snapshot?.entries[0]?.horizon, "now");
  assert.equal(writes, 1);
  stop();
});

void test("built board keeps a lane closed during editing in Finished after the save", async (t) => {
  const output = join(process.env.TMPDIR!, "closed-plan-save-board");
  const bundle = await buildBoardBundle(output);
  const fake = engine();
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1:4319/",
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  let frames: ReadableStreamDefaultController<Uint8Array> | undefined;
  let closed = false,
    saved = false,
    writes = 0;
  let release!: () => void;
  const held = new Promise<void>((resolve) => {
    release = resolve;
  });
  t.after(() => release());
  const delivery = { key: "delivery", horizon: "now", doneWhen: "", statusNote: "In progress" };
  const other = { key: "other", horizon: "now", doneWhen: "", statusNote: "Active" };
  const documents = [
    { key: "delivery", version: 1, title: "Delivery", aim: "Ship", document: "", status: "open" },
    { key: "other", version: 1, title: "Other", aim: "Ship", document: "", status: "open" },
  ];
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    if (path === "/api/engine/events")
      return new Response(
        new ReadableStream({
          start(controller) {
            frames = controller;
            controller.enqueue(new TextEncoder().encode("event: refresh\ndata: {}\n\n"));
            init?.signal?.addEventListener("abort", () => controller.close(), { once: true });
          },
        }),
      );
    if (path === "/api/engine/theme") return Response.json({ theme: null });
    if (path.endsWith("/planning/lantern/plan")) {
      if (init?.method === "PUT") {
        writes++;
        const body = JSON.parse(String(init.body));
        assert.deepEqual(body, { version: 1, lanes: [other, { ...delivery, horizon: "later" }] });
        saved = true;
        return Response.json({ version: 2, lanes: body.lanes });
      }
      if (saved) await held;
      const lanes = saved ? [other, { ...delivery, horizon: "later" }] : [delivery, other];
      return Response.json({
        version: saved ? 2 : 1,
        lanes,
        documents: documents.map((doc) =>
          doc.key === "delivery" && closed ? { ...doc, status: "done" } : doc,
        ),
        activeLanes: closed ? [other] : lanes,
        finishedLanes: closed
          ? [
              {
                ...delivery,
                ...(saved ? { horizon: "later" } : {}),
                status: "done",
                closedAtMs: 1000,
              },
            ]
          : [],
        idle: false,
      });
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
  const doc = dom.window.document;
  const control = (label: string) => doc.querySelector<HTMLElement>(`[aria-label="${label}"]`);
  dom.window.eval(`(() => { ${bundle} })()`);
  await waitFor(
    () => Boolean(doc.querySelector('[aria-label^="Planning,"]')),
    10000,
    "board ready",
  );
  doc.querySelector<HTMLElement>('[aria-label^="Planning,"]')?.click();
  await waitFor(() => Boolean(control("Edit Lantern plan")), 10000, "plan ready");
  control("Edit Lantern plan")?.click();
  await waitFor(() => Boolean(control("Move Delivery in Lantern")), 10000, "draft ready");
  control("Move Delivery in Lantern")?.click();
  await waitFor(() => Boolean(control("Move Delivery to Later in Lantern")), 10000, "move menu");
  control("Move Delivery to Later in Lantern")?.click();
  closed = true;
  frames?.enqueue(new TextEncoder().encode("event: planning\ndata: {}\n\n"));
  await waitFor(
    () => Boolean(doc.body.textContent?.includes("Done · 1")),
    10000,
    "closed projection read",
  );
  control("Save Lantern plan")?.click();
  await waitFor(
    () => Boolean(doc.body.textContent?.includes("Saved version 2.")),
    10000,
    "save acknowledged",
  );
  assert.equal(writes, 1);
  assert.ok(control("Now column")?.textContent?.includes("Other"));
  assert.ok(!control("Later column")?.textContent?.includes("Delivery"));
  assert.ok(doc.body.textContent?.includes("Finished lanes · 1"));
  release();
});

void test("built board refreshes and saves one project while another plan read is held", async (t) => {
  const fake = engine();
  const output = join(process.env.TMPDIR!, "planning-isolation-board");
  const bundle = await buildBoardBundle(output);
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1:4319/",
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  let frames: ReadableStreamDefaultController<Uint8Array> | undefined;
  let releaseReads!: () => void;
  const readsHeld = new Promise<void>((resolve) => {
    releaseReads = resolve;
  });
  t.after(() => releaseReads());
  let releaseWrite!: () => void;
  const writeHeld = new Promise<void>((resolve) => {
    releaseWrite = resolve;
  });
  t.after(() => releaseWrite());
  let lanternReads = 0,
    orbitReads = 0,
    writes = 0;
  let version = 1;
  let horizon = "now";
  const documents = [
    {
      key: "delivery",
      version: 1,
      title: "Delivery",
      aim: "Ship the change",
      document: "Fixture Markdown",
      status: "open",
    },
  ];
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    if (path === "/api/engine/events")
      return new Response(
        new ReadableStream({
          start(controller) {
            frames = controller;
            controller.enqueue(new TextEncoder().encode("event: refresh\ndata: {}\n\n"));
            init?.signal?.addEventListener("abort", () => controller.close(), { once: true });
          },
        }),
      );
    if (path === "/api/engine/theme") return Response.json({ theme: null });
    if (path === "/api/engine/settings/projects") {
      const settings = await (await fake.fetcher(input, init)).json();
      settings.settings.value.projects.nebula = {
        name: "Nebula",
        archived: false,
        repositories: [{ origin: "example/nebula", path: "/work/nebula", base: "main" }],
      };
      return Response.json(settings);
    }
    if (path.endsWith("/planning/lantern/plan")) {
      lanternReads++;
      await readsHeld;
      return fake.fetcher(input, init);
    }
    if (path.endsWith("/planning/Orbit_Main/plan")) {
      if (init?.method === "PUT") {
        writes++;
        const body = JSON.parse(String(init.body));
        assert.equal(body.version, 2);
        await writeHeld;
        version = 3;
        horizon = body.lanes[0].horizon;
        return Response.json({ version, lanes: body.lanes });
      }
      orbitReads++;
      const snapshot = {
        version,
        lanes: [{ key: "delivery", horizon, doneWhen: "", statusNote: "In progress" }],
        documents,
        idle: false,
      };
      return Response.json(snapshot);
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
  const doc = dom.window.document;
  const control = (label: string) => doc.querySelector<HTMLElement>(`[aria-label="${label}"]`);
  const framesTogether = () =>
    frames?.enqueue(
      new TextEncoder().encode("event: planning\ndata: {}\n\nevent: planning\ndata: {}\n\n"),
    );
  dom.window.eval(`(() => { ${bundle} })()`);
  await waitFor(
    () => Boolean(doc.querySelector('[aria-label^="Planning,"]')),
    10000,
    "board ready",
  );
  doc.querySelector<HTMLElement>('[aria-label^="Planning,"]')?.click();
  await waitFor(
    () => lanternReads >= 1 && Boolean(doc.querySelector('[aria-label^="Status for Orbit:"]')),
    10000,
    "first project held and Orbit ready",
  );
  doc.querySelector<HTMLElement>('[aria-label^="Status for Orbit:"]')?.click();
  await waitFor(() => Boolean(control("Edit Orbit plan")), 10000, "Orbit selected");
  version = 2;
  horizon = "next";
  framesTogether();
  await waitFor(
    () => orbitReads >= 2 && Boolean(control("Next column")?.textContent?.includes("Delivery")),
    10000,
    "later Orbit revision while Lantern held",
  );
  assert.equal(orbitReads, 2, "coalesced pushes trigger one Orbit read");
  assert.equal(lanternReads, 2, "coalesced pushes trigger one Lantern read");
  assert.doesNotMatch(doc.body.textContent ?? "", /CancelledError|could not be refreshed/);
  control("Edit Orbit plan")?.click();
  await waitFor(() => Boolean(control("Move Delivery in Orbit")), 10000, "Orbit draft");
  control("Move Delivery in Orbit")?.click();
  await waitFor(() => Boolean(control("Move Delivery to Later in Orbit")), 10000, "move menu");
  control("Move Delivery to Later in Orbit")?.click();
  await waitFor(() => Boolean(control("Save Orbit plan")), 10000, "save control");
  control("Save Orbit plan")?.click();
  await waitFor(() => writes === 1, 10000, "write held");
  control("Save Orbit plan")?.click();
  assert.equal(writes, 1, "pending project cannot submit twice");
  assert.doesNotMatch(
    doc.body.textContent ?? "",
    /CancelledError|could not be refreshed|Save when it reads again/,
  );
  doc.querySelector<HTMLElement>('[aria-label^="Status for Nebula:"]')?.click();
  await waitFor(
    () => Boolean(control("Edit Nebula plan")),
    10000,
    "Nebula selected while Orbit saves",
  );
  assert.equal((control("Edit Nebula plan") as HTMLButtonElement).disabled, false);
  assert.doesNotMatch(doc.body.textContent ?? "", /CancelledError|could not be refreshed/);
  doc.querySelector<HTMLElement>('[aria-label^="Status for Orbit:"]')?.click();
  releaseWrite();
  await waitFor(
    () =>
      Boolean(doc.body.textContent?.includes("Saved version 3.")) &&
      Boolean(control("Edit Orbit plan")),
    10000,
    "save acknowledged and editing released",
  );
  assert.equal((control("Edit Orbit plan") as HTMLButtonElement).disabled, false);
  assert.equal(writes, 1);
  releaseReads();
  await waitFor(
    () => Boolean(doc.querySelector('[aria-label^="Status for Lantern:"]')),
    10000,
    "held project settles after release",
  );
  assert.ok(control("Later column")?.textContent?.includes("Delivery"));
});

void test("a committed plan wins over an overlapping read without suppressing another project", async () => {
  const fake = engine();
  let release!: () => void;
  const held = new Promise<void>((resolve) => {
    release = resolve;
  });
  let lanternRead = false;
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      const path = String(url);
      if (path.endsWith("/planning/lantern/plan")) {
        lanternRead = true;
        await held;
      }
      if (path.endsWith("/planning/Orbit_Main/plan") && init?.method === "PUT")
        return Response.json({
          version: 2,
          lanes: [{ key: "delivery", horizon: "later", doneWhen: "", statusNote: "In progress" }],
        });
      return fake.fetcher(url, init);
    }),
  );
  const events: Array<{ kind: string; project?: string; plan?: { version: number } }> = [];
  const stop = listenForPlanningProgress(adapter.rust, (event) => events.push(event));
  const reading = adapter.rpc(contract_plans, {});
  await waitFor(
    () => lanternRead && events.some((event) => event.project === projectKey("Orbit_Main")),
    4000,
    "overlapping read",
  );
  await adapter.rpc(contract_planSet, {
    project: projectKey("Orbit_Main"),
    version: 1,
    entries: [{ lane: "delivery", note: "In progress", horizon: "later", doneWhen: "" }],
    author: "operator",
  });
  await waitFor(
    () =>
      events.some(
        (event) => event.project === projectKey("Orbit_Main") && event.plan?.version === 2,
      ),
    4000,
    "saved plan published",
  );
  release();
  const plans = await reading;
  assert.equal(plans.find((plan) => plan.project === projectKey("Orbit_Main"))?.version, 2);
  assert.ok(events.some((event) => event.project === "lantern" && event.plan?.version === 1));
  stop();
});

void test("plan acknowledgment does not wait for scope verification or publish into changed scope", async () => {
  for (const scenario of ["allowed", "removed", "repaired", "failed"] as const) {
    const fake = engine();
    let committed = false,
      writes = 0,
      registryStarted = false,
      registryFinished = false;
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const adapter = createRustAdapter(
      createRustApi(async (url, init) => {
        const path = String(url);
        if (path.endsWith("/planning/lantern/plan") && init?.method === "PUT") {
          writes++;
          committed = true;
          return Response.json({
            version: 2,
            lanes: [{ key: "delivery", horizon: "later", doneWhen: "", statusNote: "Saved" }],
          });
        }
        if (committed && path === "/api/engine/settings/projects") {
          registryStarted = true;
          await held;
          registryFinished = true;
          if (scenario === "failed")
            return Response.json({ error: "unavailable" }, { status: 503 });
          const response = await fake.fetcher(url, init);
          const body = await response.json();
          if (scenario === "removed") delete body.settings.value.projects.lantern;
          return Response.json(body);
        }
        return fake.fetcher(url, init);
      }),
    );
    await adapter.rpc(contract_plans, {});
    const events: Array<{ project?: string; plan?: contract_PlanningPlanSnapshot }> = [];
    const stop = listenForPlanningProgress(adapter.rust, (event) => {
      if (event.kind === "settle") events.push(event);
    });
    const saved = await adapter.rpc(contract_planSet, {
      project: "lantern",
      version: 1,
      entries: [{ lane: "delivery", horizon: "later", note: "Saved" }],
      author: "operator",
    });
    assert.equal(saved.version, 2);
    await waitFor(() => registryStarted, 4000, "scope verification held");
    assert.equal(events.length, 0);
    if (scenario === "repaired") {
      fake.setSession({ id: "new-session", canEditSettings: true });
      await adapter.refreshSession();
    }
    release();
    await waitFor(() => registryFinished, 4000, "scope verification released");
    if (scenario === "allowed") {
      await waitFor(
        () => events.some((event) => event.project === "lantern"),
        4000,
        "authorized publication",
      );
      assert.equal(events[0]?.plan?.version, 2);
    } else {
      // Let the verification continuation settle before checking for publication.
      await new Promise((resolve) => setTimeout(resolve, 20));
      assert.equal(events.length, 0, scenario);
    }
    assert.equal(writes, 1);
    stop();
  }
});

void test("a newer plan read held across save publication is retained", async () => {
  const fake = engine();
  let holdRead = false,
    readStarted = false;
  let release!: () => void;
  const held = new Promise<void>((resolve) => {
    release = resolve;
  });
  const lane = { key: "delivery", horizon: "now", doneWhen: "", statusNote: "Newer" };
  const documents = [
    { key: "delivery", version: 1, title: "Delivery", aim: "Ship", document: "", status: "open" },
  ];
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      if (String(url).endsWith("/planning/lantern/plan")) {
        if (init?.method === "PUT")
          return Response.json({ version: 2, lanes: [{ ...lane, horizon: "later" }] });
        if (holdRead) {
          readStarted = true;
          await held;
          return Response.json({ version: 3, lanes: [lane], documents, idle: false });
        }
      }
      return fake.fetcher(url, init);
    }),
  );
  await adapter.rpc(contract_plans, {});
  const events: Array<{ project?: string; plan?: contract_PlanningPlanSnapshot }> = [];
  const stop = listenForPlanningProgress(adapter.rust, (event) => {
    if (event.kind === "settle") events.push(event);
  });
  holdRead = true;
  const reading = adapter.rpc(contract_plans, {});
  await waitFor(() => readStarted, 4000, "newer read held");
  await adapter.rpc(contract_planSet, {
    project: "lantern",
    version: 1,
    entries: [{ lane: "delivery", horizon: "later", note: "Newer" }],
    author: "operator",
  });
  await waitFor(
    () => events.some((event) => event.project === "lantern" && event.plan?.version === 2),
    4000,
    "save published",
  );
  release();
  const plans = await reading;
  assert.equal(plans.find((plan) => plan.project === "lantern")?.version, 3);
  assert.equal(events.filter((event) => event.project === "lantern").at(-1)?.plan?.version, 3);
  stop();
});

void test("plan reads retain the newest version across a same-pairing session refresh", async () => {
  for (const readVersion of [2, 4]) {
    const fake = engine();
    let releasePlan!: () => void, releaseRegistry!: () => void, releaseSession!: () => void;
    const planGate = new Promise<void>((resolve) => {
      releasePlan = resolve;
    });
    const registryGate = new Promise<void>((resolve) => {
      releaseRegistry = resolve;
    });
    const sessionGate = new Promise<void>((resolve) => {
      releaseSession = resolve;
    });
    let holdPlan = false,
      holdRegistry = false,
      holdSession = false;
    let planStarted = false,
      registryStarted = false,
      sessionStarted = false;
    const lane = { key: "delivery", horizon: "now", doneWhen: "", statusNote: "Plan" };
    const adapter = createRustAdapter(
      createRustApi(async (url, init) => {
        const path = String(url);
        if (holdSession && path.endsWith("/session")) {
          sessionStarted = true;
          await sessionGate;
        }
        if (holdRegistry && path.endsWith("/settings/projects")) {
          registryStarted = true;
          await registryGate;
        }
        if (path.endsWith("/planning/lantern/plan")) {
          if (init?.method === "PUT") {
            holdRegistry = true;
            return Response.json({ version: 3, lanes: [lane] });
          }
          if (holdPlan) {
            planStarted = true;
            await planGate;
            return Response.json({
              version: readVersion,
              lanes: [lane],
              documents: [],
              idle: false,
            });
          }
          return Response.json({ version: 1, lanes: [lane], documents: [], idle: false });
        }
        return fake.fetcher(url, init);
      }),
    );
    const initial = await adapter.rpc(contract_plans, {});
    assert.equal(initial.find((p) => p.project === "lantern")?.version, 1);
    const versions: Array<number | undefined> = [];
    const stop = listenForPlanningProgress(adapter.rust, (event) => {
      if (event.kind === "settle" && event.project === "lantern")
        versions.push(event.plan?.version);
    });
    holdPlan = true;
    const read = adapter.rpc(contract_plans, {});
    await waitFor(() => planStarted, 4000, "older project read pending");
    const saved = await adapter.rpc(contract_planSet, {
      project: "lantern",
      version: 2,
      entries: [{ lane: "delivery", horizon: "now", note: "Plan" }],
      author: "operator",
    });
    assert.equal(saved.version, 3);
    await waitFor(() => registryStarted, 4000, "publication registry pending");
    holdSession = true;
    const refresh = adapter.refreshSession();
    await waitFor(() => sessionStarted, 4000, "session refresh pending");
    releaseRegistry();
    await new Promise((resolve) => setImmediate(resolve));
    releasePlan();
    await new Promise((resolve) => setImmediate(resolve));
    releaseSession();
    await refresh;
    const plans = await read;
    assert.deepEqual(
      { versions, aggregate: plans.find((p) => p.project === "lantern")?.version },
      { versions: readVersion > 3 ? [3, readVersion] : [3], aggregate: Math.max(3, readVersion) },
    );
    stop();
  }
});

void test("plan projection reads milestone status and keeps the plan on refresh failure", async () => {
  const fake = engine();
  let fail = false;
  const fetcher: typeof fetch = async (url, init) => {
    if (String(url).endsWith("/planning/Orbit_Main/milestones")) {
      if (fail) return Response.json({ error: "milestones unavailable" }, { status: 500 });
      return Response.json([
        {
          projectId: "Orbit_Main",
          id: "m1",
          revision: 3,
          title: "Cut",
          scope: "",
          targetKind: "release",
          status: "qa",
          qaTaskId: "qa-1",
          members: [{ laneKey: "Delivery", state: "active", laneStatus: "done", complete: true }],
        },
      ]);
    }
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const result = await adapter.rpc(contract_plans, {});
  const milestone = result.find((plan) => plan.milestones?.length)?.milestones?.[0];
  assert.equal(milestone?.status, "qa");
  assert.equal(milestone?.members[0]?.laneStatus, "done");
  assert.equal(milestone?.qaTaskId, "qa-1");
  fail = true;
  const retained = await adapter.rpc(contract_plans, {});
  assert.deepEqual(
    retained.find(
      (plan) => plan.project === result.find((item) => item.milestones?.length)?.project,
    )?.milestones,
    [],
  );
});

void test("a failed or malformed milestone read leaves a cold plan visible and reports the issue", async () => {
  for (const mode of ["error", "malformed"] as const) {
    const fake = engine();
    const fetcher: typeof fetch = async (url, init) => {
      if (String(url).endsWith("/planning/Orbit_Main/milestones"))
        return mode === "error"
          ? Response.json({ error: "milestones unavailable" }, { status: 500 })
          : Response.json([{ id: "invalid" }]);
      return fake.fetcher(url, init);
    };
    const adapter = createRustAdapter(createRustApi(fetcher));
    let issues: string[] = [];
    const stop = listenForPlanningIssues(adapter.rust, (collection, found) => {
      if (collection === "Plans") issues = found;
    });
    const plans = await adapter.rpc(contract_plans, {});
    const plan = plans.find((entry) => entry.project === projectKey("Orbit_Main"));
    assert.ok(plan?.entries.length);
    assert.deepEqual(plan.milestones, []);
    assert.ok(issues.some((issue) => issue.includes("Orbit_Main milestones")));
    stop();
  }
});
