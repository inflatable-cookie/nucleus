import { createSettler } from "./support/fixtures";
import { uiSnapshot } from "../shared/board-contracts";
import type { UiBoard } from "../shared/schema/state";
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
// The host wraps contributed components with these providers from the SDK's host
// entry. A static import keeps them in the same module cache the client bundle's
// own SDK imports resolve to (one React context instance).
import { PluginRpcProvider } from "./support/board-shell";
import { boardShellPlugin, mount, required, installNativeStubs } from "./support/render";
import { acrossViews, openView, planningEntry, showInView } from "./support/inbox";
/** The inbox lists one view at a time; card reads reach every view (support/inbox.ts). */
const mountInbox = (element: React.ReactElement) => acrossViews(mount(element));
import { build } from "esbuild";
import { createRequire } from "node:module";

import { BOARD_STATE_KEY } from "../client/board-state";
import { rustSurfaceProps } from "./support/rust-surface";

installNativeStubs();

type QueueModule = typeof import("../client/queue");
let queue: QueueModule;
const load = async () => {
  queue = await import("../client/queue");
  return queue;
};
const loadBundle = async () => {
  const built = await build({
    entryPoints: [new URL("../client/queue.tsx", import.meta.url).pathname],
    bundle: true,
    plugins: [boardShellPlugin],
    platform: "node",
    format: "cjs",
    packages: "external",
    write: false,
  });
  const bytes = required(built.outputFiles[0], "the built queue bundle").text;
  const compiled = { exports: {} as QueueModule };
  new Function("require", "module", "exports", bytes)(
    createRequire(import.meta.url),
    compiled,
    compiled.exports,
  );
  queue = compiled.exports;
};

const h = React.createElement;
const c = new Proxy({}, { get: () => "#000" }) as never;

const repo = { origin: "owner/app", path: "/app" };

/** The board read's narrow card row for a lead; lead.get still serves the full record on selection. */
const makeLead = (id: string, tags: string[]) => ({
  id,
  title: id,
  preview: `Body of ${id}`,
  repositories: [repo],
  lanes: [],
  tags,
  state: "open" as const,
  version: 1,
});
const project = {
  key: "app",
  name: "App",
  repositories: [repo],
  primary: repo,
};
const board = {
  revision: 1,
  paused: false,
  error: "",
  projectLimit: 5,
  profiles: [],
  pool: [],
  availability: [],
  projects: [project],
};

let fullFetches = 0;
let leadRows: unknown[] = [];
const invoke = async (method: string, _input: unknown) => {
  if (method === "queue.ui-snapshot") {
    fullFetches++;
    // Keep the first board fetch in flight across the second surface's mount.
    await new Promise((resolve) => setTimeout(resolve, 50));
    return board;
  }
  if (method === "queue.service-state")
    return {
      state: "running",
      detail: "",
      error: "",
      ready: true,
      paused: false,
      hostId: "host",
    };
  if (method === "rust.planning-projects")
    return {
      projects: board.projects,
      canEditSettings: true,
      repositoryBadges: {},
    };
  if (method === "lead.board") return { cards: leadRows };
  if (
    method === "queue.plans" ||
    method === "papercut.list" ||
    method === "draft.list" ||
    method === "decision.list"
  )
    return [];
  return {};
};

/** The surface props for one mount: the web app's theme and layout, plus this client's Rust surface props. */
const surfacePropsFor = (client: QueryClient) => ({
  theme: { colors: c },
  host: { id: "host", label: "Host" },
  layout: { compact: false, platform: "ios" as const },
  ...rustSurfaceProps(client),
});

/** One Queue surface; `client` is shared across surfaces so they observe one query. */
function surfaceTree(client: QueryClient) {
  return h(QueryClientProvider, {
    client,
    children: h(PluginRpcProvider, {
      invoke,
      children: h(queue.MainSurface as never, surfacePropsFor(client)),
    }),
  });
}

/** Yield until the probe holds or the attempt budget runs out. Each attempt waits
 * real time so react-query's batching and in-flight stub timers can land. */
const settle = createSettler({ attempts: 300, intervalMs: 5, label: "the surface did not settle" });

void test("two board surfaces hydrate one board projection: a surface mounting after the board is cached renders at once and both keep planning", async () => {
  await load();
  const client = new QueryClient();
  const first = mountInbox(surfaceTree(client));
  await settle(() => client.getQueryData<UiBoard>(BOARD_STATE_KEY)?.revision === 1);
  // The second surface mounts with the board already cached, as a host opening a
  // second board does while the first is running.
  const second = mountInbox(surfaceTree(client));
  // It hydrates from the shared cached projection at once — no wait for its own poll.
  assert.ok(
    client.getQueryData<UiBoard>(BOARD_STATE_KEY)?.revision === 1,
    "the second surface renders the board without waiting for its own poll",
  );
  // A board refresh re-reads the shared snapshot on the Queue view; Planning reads its own projection.
  await client.refetchQueries({ queryKey: ["nucleus", "state"] });
  assert.ok(fullFetches >= 2, "the refresh re-read the board snapshot");
  // Both surfaces reach the planning projection: sections and plan reads work on each.
  second.press(planningEntry);
  await settle(() => Boolean(second.raw.query("Plan for App")));
  first.press(planningEntry);
  await settle(() => Boolean(first.raw.query("Plan for App")));
  // A refresh of the planning projection keeps it on both surfaces.
  await client.refetchQueries({ queryKey: ["nucleus", "planning-projects"] });
  assert.ok(Boolean(second.raw.query("Plan for App")), "planning survives the board refresh");
  assert.ok(
    Boolean(first.raw.query("Plan for App")) && Boolean(second.raw.query("Plan for App")),
    "both surfaces keep the projection through a board refresh",
  );
  first.update(h("View", null));
  second.update(h("View", null));
});

void test("026 rendered bundle in dark theme lists leads and papercuts as separate menu views and filters only leads by tag", async () => {
  await loadBundle();
  // The board read's narrow card rows; lead.get still serves the full record on selection.
  // A briefed lead has left Triage through its own projection filter, so its tag must not
  // appear in the filter even though the read still carries it as a card candidate.
  const briefed = {
    ...makeLead("Briefed", ["briefed"]),
    state: "promoted" as const,
  };
  leadRows = [makeLead("Tagged", ["papercut"]), makeLead("Plain", ["idea"]), briefed];
  const client = new QueryClient();
  const dark = new Proxy(
    { surface0: "#111111", surface1: "#1b1b1b", foreground: "#eeeeee" },
    { get: (value, key) => value[key as keyof typeof value] ?? "#888888" },
  ) as never;
  const ui = mountInbox(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke,
        children: h(queue.MainSurface as never, {
          ...surfacePropsFor(client),
          theme: { colors: dark },
        }),
      }),
    }),
  );
  try {
    // The board read lands after the lead read, so wait for both before counting anything.
    await settle(
      () =>
        ui.text().includes("Tagged") &&
        ui.text().includes("Plain") &&
        !ui.text().includes("Loading…"),
    );
    // Leads and Papercuts are menu entries of their own, each with its real total (Tom, 2026-11-21).
    openView(ui, "Leads");
    const leads = ui.raw;
    assert.ok(leads.query("Leads, 1") && leads.query("Papercuts, 1"));
    assert.equal(leads.query(/^(Leads|Papercuts) tab, /), undefined, "no tab switch inside Leads");
    assert.ok(leads.text().includes("Plain") && !leads.text().includes("Tagged"));
    // The tag filter sits in the list header, after the item count (Tom, 2026-11-21).
    assert.ok(leads.text().includes("1 item"));
    // A dropdown of the tags the Leads view shows, with counts (Tom, 2026-10-15). Papercuts are
    // their own list, so the reserved papercut tag is never offered here.
    leads.press("Filter leads by tag, All tags (1)");
    assert.deepEqual(
      leads.all(/^Filter leads by tag: /).map((node) => node.props.accessibilityLabel),
      ["Filter leads by tag: All tags (1)", "Filter leads by tag: idea (1)"],
    );
    assert.ok(
      !leads.text().includes("Reserved"),
      "no reserved group: the papercut tag is not offered",
    );
    assert.equal(
      leads.query(/^Filter leads by tag: briefed/),
      undefined,
      "a tag only on briefed leads is not offered",
    );
    leads.press("Filter leads by tag: idea (1)");
    assert.ok(leads.text().includes("Plain"));
    // Papercuts are their own list, unfiltered by the Leads tag (Tom, 2026-11-21).
    openView(ui, "Papercuts");
    assert.ok(ui.raw.text().includes("Tagged") && !ui.raw.text().includes("Plain"));
    assert.equal(
      ui.raw.query(/^Filter leads by tag/),
      undefined,
      "the papercut list has no tag filter",
    );
    // Back on Leads, the tag filter still narrows the list.
    openView(ui, "Leads");
    assert.ok(ui.raw.text().includes("Plain") && !ui.raw.text().includes("Tagged"));
  } finally {
    ui.update(h("View", null));
    leadRows = [];
    client.clear();
  }
});

/** A board whose planning lists follow per-domain revisions (task 1030). */
function domainBoard() {
  const counts = new Map<string, number>();
  const planning = { leads: 1, decisions: 1, plans: 1 };
  let revision = 10;
  let leadRead: (() => Promise<unknown>) | null = null;
  const lead = (id: string) => ({
    id,
    title: id,
    preview: `Body of ${id}`,
    repositories: [repo],
    lanes: [],
    tags: [],
    state: "open" as const,
    version: 1,
  });
  const rows = [lead("Steady lead")];
  const rpc = async (method: string, input: unknown) => {
    counts.set(method, (counts.get(method) ?? 0) + 1);
    if (method === "queue.ui-snapshot") {
      return { ...board, revision, planning: { ...planning } };
    }
    if (method === "lead.board" && leadRead) return leadRead();
    if (method === "lead.board") return { cards: rows };
    return invoke(method, input);
  };
  const reads = () =>
    ["lead.board", "decision.list", "queue.plans"].map((method) => counts.get(method) ?? 0);
  const calls = (method: string) => counts.get(method) ?? 0;
  /** A run event or telemetry write: the board revision moves, no planning domain does. */
  const unrelatedWrite = () => {
    revision++;
  };
  const leadWrite = () => {
    revision++;
    planning.leads++;
  };
  return {
    rpc,
    reads,
    calls,
    rows,
    lead,
    unrelatedWrite,
    leadWrite,
    holdLeads: (read: (() => Promise<unknown>) | null) => {
      leadRead = read;
    },
  };
}

function mountDomainBoard(
  client: QueryClient,
  rpc: (method: string, input: unknown) => Promise<unknown>,
  compact = false,
) {
  return mountInbox(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: rpc,
        children: h(queue.MainSurface as never, {
          ...surfacePropsFor(client),
          layout: { compact, platform: "ios" as const },
        }),
      }),
    }),
  );
}

void test("377 rendered: the Leads list reads the bounded lead.board projection and no full lead record", async () => {
  await load();
  const board = domainBoard();
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const ui = mountDomainBoard(client, board.rpc);
  try {
    await settle(() => showInView(ui, "Steady lead"));
    assert.ok(ui.text().includes("Steady lead"), "the Leads list shows the bounded card");
    assert.ok(board.calls("lead.board") >= 1, "the list reads lead.board");
    assert.equal(board.calls("lead.list"), 0, "no full lead page is read for a list");
    assert.equal(board.calls("lead.get"), 0, "a list reads no full lead record");
  } finally {
    ui.update(h("View", null));
  }
});

void test("an unavailable decision read stays visible on the board", async () => {
  await load();
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const rpc = async (method: string, input: unknown) => {
    if (method === "decision.list") throw Error("Decisions unavailable");
    return invoke(method, input);
  };
  const ui = mountInbox(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: rpc,
        children: h(queue.MainSurface as never, surfacePropsFor(client)),
      }),
    }),
  );
  try {
    await settle(() => ui.text().includes("Decisions unavailable"));
  } finally {
    ui.update(h("View", null));
    client.clear();
  }
});

/** A full projection whose per-domain planning revision marks which board it is. */
function boardWithRevision(revision: number, leads: number, projectLimit = 5) {
  return {
    ...board,
    revision,
    projectLimit,
    planning: { leads, decisions: 0, plans: 0 },
  };
}

void test("a board read keeps newer projections and a replacement can restart its revision", async () => {
  await load();
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  let response = uiSnapshot.output.parse(boardWithRevision(6, 6, 5));

  const rpc = async (method: string, input: unknown) => {
    if (method === "queue.ui-snapshot") {
      return response;
    }
    return invoke(method, input);
  };
  const ui = mountInbox(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: rpc,
        children: h(queue.MainSurface as never, surfacePropsFor(client)),
      }),
    }),
  );

  try {
    await settle(() => client.getQueryData<UiBoard>(BOARD_STATE_KEY)?.revision === 6);

    response = uiSnapshot.output.parse(boardWithRevision(6, 6, 8));
    await client.refetchQueries({ queryKey: BOARD_STATE_KEY, exact: true });
    assert.equal(client.getQueryData<UiBoard>(BOARD_STATE_KEY)?.revision, 6);
    assert.equal(client.getQueryData<UiBoard>(BOARD_STATE_KEY)?.projectLimit, 8);
    assert.equal(client.getQueryData<UiBoard>(BOARD_STATE_KEY)?.planning?.leads, 6);

    response = uiSnapshot.output.parse(boardWithRevision(1, 1, 5));
    await client.refetchQueries({ queryKey: BOARD_STATE_KEY, exact: true });
    await settle(() => client.getQueryData<UiBoard>(BOARD_STATE_KEY)?.revision === 1);
    const replacement = client.getQueryData<UiBoard>(BOARD_STATE_KEY);
    assert.equal(replacement?.planning?.leads, 1);
    assert.equal(client.getQueryData<UiBoard>(BOARD_STATE_KEY)?.revision, 1);
  } finally {
    ui.update(h("View", null));
    client.clear();
  }
});
