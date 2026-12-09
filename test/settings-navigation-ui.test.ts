import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { mount, installNativeStubs } from "./support/render";
import { HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS } from "./support/budgets";
import { createSettler } from "./support/fixtures";

installNativeStubs();
const h = React.createElement;
const colors = new Proxy({}, { get: () => "#123" }) as never;
// Query notifications use timers; a turn count can expire before their timer runs.
const settle = createSettler({
  timeoutMs: HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
  intervalMs: 25,
  label: "Timed out waiting for screen to settle",
});
const board = {
  revision: 1,
  canEditSettings: true,
  hostId: "host",
  paused: false,
  error: "",
  globalLimit: 32,
  projectLimit: 5,
  tasks: [],
  profiles: [],
  pool: [],
  availability: [],
  assignments: {},
  recentAssignments: {},
  lanes: [],
  projects: [],
  projectLimitOverrides: {},
  projectInFlightLimitOverrides: {},
  prStates: {},
  usage: { level: "normal", setLevel: "normal", until: null, expired: false },
};
const capacity = {
  revision: "limits-0",
  effective: {
    heavySlots: 5,
    totalSlots: 32,
    globalLimit: 32,
    projectLimit: 5,
    hostCallLimit: 6,
    operatorDefaultHostKind: "paseo",
  },
};

async function screen(
  width: number,
  invoke: (method: string) => Promise<unknown>,
  layoutCompact = false,
) {
  const { QueueSettingsScreen } = await import("../client/settings-screen");
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: invoke as never,
        children: h(QueueSettingsScreen as never, {
          theme: { colors },
          layout: { compact: layoutCompact, platform: "ios" },
          host: { id: "host", label: "Host" },
        }),
      }),
    }),
  );
  ui.get("Nucleus settings").props.onLayout({
    nativeEvent: { layout: { width } },
  });
  return ui;
}
const missing = async () => [];
const usageOf = (state: Record<string, unknown>) => ({
  availability: state.availability ?? [],
  assignments: state.assignments ?? {},
  recentAssignments: state.recentAssignments ?? {},
  recentAssignmentSample: state.recentAssignmentSample ?? 0,
  recentAssignmentRoles: state.recentAssignmentRoles ?? {
    worker: { counts: {}, sample: 0 },
    reviewer: { counts: {}, sample: 0 },
  },
});
const invokeBoard = async (method: string) =>
  method === "rust.profile-usage"
    ? usageOf(board)
    : method === "queue.ui-snapshot"
      ? board
      : method === "queue.capacity-state"
        ? capacity
        : missing();

type Node = {
  type: string;
  props: Record<string, any>;
  children: Array<Node | string>;
};
const tabsOf = (ui: Awaited<ReturnType<typeof screen>>) =>
  ui.get("Settings sections").children.filter((node): node is Node => typeof node !== "string");
const SECTIONS = [
  "Dispatch limits",
  "Profiles",
  "Projects",
  "Hosts",
  "Storage",
  "GitHub",
  "MCP Tokens",
  "Devices",
];

void test("one row of five tabs at every width, the same at a narrow host, the Paseo settings column and a wide page", async (t) => {
  // nucleus#963: no dropdown and no rail; the host's compact flag changes nothing.
  for (const [width, compact] of [
    [390, true],
    [640, true],
    [688, true],
    [1024, false],
    [900, true],
  ] as const) {
    const ui = await screen(width, invokeBoard, compact);
    t.after(() => ui.update(h("View")));
    await settle(() => ui.text().includes("Usage level"));
    const row = ui.get("Settings sections");
    assert.equal(row.type, "View", `${width}: a plain row, no scroller`);
    assert.equal(row.props.style.flexDirection, "row");
    assert.equal(row.props.style.flexWrap, "nowrap", `${width}: the tabs never wrap`);
    assert.notEqual(row.props.horizontal, true, `${width}: no horizontal scroll`);
    assert.deepEqual(
      tabsOf(ui).map((tab) => tab.props.accessibilityLabel),
      SECTIONS,
      `${width}: every section is a tab`,
    );
    assert.equal(
      ui.query("Settings section, Dispatch limits"),
      undefined,
      `${width}: no section dropdown`,
    );
    assert.equal(
      ui.get("Dispatch limits").props.accessibilityState.selected,
      true,
      `${width}: Limits opens first`,
    );
    assert.equal(ui.ofType("Modal").length, 0, `${width}: no dialog for section navigation`);
  }
});

void test("the tabs show the short labels and keep the full names for a screen reader", async (t) => {
  const ui = await screen(688, invokeBoard, true);
  t.after(() => ui.update(h("View")));
  await settle(() => ui.text().includes("Usage level"));
  const shown = tabsOf(ui).map((tab) =>
    (function text(node: Node | string): string {
      return typeof node === "string" ? node : node.children.map(text).join("");
    })(tab),
  );
  assert.deepEqual(shown, [
    "Limits",
    "Profiles",
    "Projects",
    "Hosts",
    "Storage",
    "GitHub",
    "MCP",
    "Devices",
  ]);
  assert.equal(
    tabsOf(ui).some((tab) => tab.props.accessibilityLabel === "Subscriptions"),
    false,
    "no Subscriptions tab",
  );
});

void test("each tab opens its section and stays ticked; the content takes the full width", async () => {
  const ui = await screen(1024, invokeBoard);
  await settle(() => ui.text().includes("Usage level"));
  for (const section of ["Profiles", "Dispatch limits"] as const) {
    ui.press(section);
    if (section === "Profiles") await settle(() => ui.text().includes("No profiles yet"));
    if (section === "Dispatch limits") await settle(() => ui.text().includes("Usage level"));
    for (const tab of tabsOf(ui))
      assert.equal(
        tab.props.accessibilityState.selected,
        tab.props.accessibilityLabel === section,
        `${section}: only its tab is ticked`,
      );
  }
  // No rail beside the content: the screen's children stack in one column.
  assert.equal(
    ui.ofType("ScrollView").some((node) => node.props.style?.width === 190),
    false,
    "no section rail",
  );
  ui.update(h("View"));
});

void test("projects distinguish loading, failure and empty results", async () => {
  let rejectProjects!: (e: Error) => void;
  const pending = new Promise((_resolve, reject) => {
    rejectProjects = reject;
  });
  const ui = await screen(1024, async (method) => {
    if (method === "rust.profile-usage") return usageOf(board);
    if (method === "queue.ui-snapshot") return board;
    if (method === "queue.capacity-state") return capacity;
    if (method === "project.settings") return pending;
    return [];
  });
  await settle(() => ui.text().includes("Usage level"));
  assert.equal(ui.query("Repositories"), undefined, "Projects replaced Repositories");
  ui.press("Projects");
  await settle(() => ui.text().includes("Loading projects"));
  rejectProjects(new Error("offline"));
  await settle(() => ui.text().includes("Couldn't load projects"));
  assert.ok(ui.get("Retry projects"));
  ui.update(h("View"));
});

void test("Storage remains visible while the board state is loading", async () => {
  const { hintSettingsSection } = await import("../client/settings-hint");
  hintSettingsSection("storage");
  const pending = new Promise<unknown>(() => {});
  const ui = await screen(1024, async (method) => {
    if (method === "queue.ui-snapshot" || method === "queue.work-storage") return pending;
    return missing();
  });
  try {
    await settle(() => ui.text().includes("Loading storage paths"));
  } finally {
    ui.update(h("View"));
  }
});

void test("backup warning waits for the storage read and planner settings hide operator controls", async () => {
  const pending = new Promise<unknown>(() => {});
  const ui = await screen(1024, async (method) => {
    if (method === "queue.ui-snapshot") return { ...board, canEditSettings: false };
    if (method === "rust.profile-usage") return usageOf(board);
    if (method === "queue.work-storage") return pending;
    return missing();
  });
  await settle(() => tabsOf(ui).length === 2);
  assert.doesNotMatch(ui.text(), /No verified backup yet|Backups are failing/);
  assert.ok(ui.query("Profiles"));
  assert.ok(ui.query("Hosts"));
  assert.equal(ui.query("Dispatch limits"), undefined);
  ui.update(h("View"));
});

void test("Settings backup health banner distinguishes fresh, stale, missing and failing backups and opens Storage", async (t) => {
  const { BACKUP_STALE_AFTER_MS } = await import("../shared/schema/backup");
  const { workStorageStateSchema } = await import("../shared/schema/work-storage");
  const now = Date.now();
  const makeStorage = (backups: { verified: number; newestAt: string | null; issues: number }) =>
    workStorageStateSchema.parse({
      workRoot: "/workspace/volume/worktrees/nucleus",
      worktreesRoot: "/workspace/volume/worktrees/nucleus",
      backupRoot: "/workspace/volume/archives/nucleus-backups",
      scratchRoot: "/workspace/volume/scratch/nucleus",
      logRoot: "/workspace/volume/logs/nucleus",
      buildsRoot: "/workspace/volume/builds/nucleus",
      home: "/workspace/home/engine",
      placement: "internal",
      activePlacement: "internal",
      databaseRoot: "/workspace/home/engine/db",
      defaults: null,
      overrides: {
        workRoot: null,
        scratchRoot: null,
        logRoot: null,
        buildsRoot: null,
      },
      retired: null,
      retention: { keepNewest: 5, maxAgeDays: 30 },
      backups,
      configBackups: { verified: 2, newestAt: new Date(now - 60_000).toISOString(), issues: 0 },
      retainedRoots: [],
      appliesOnRestart: true,
    });

  // Fresh verified backup: no warning banner across Settings.
  const freshUi = await screen(1024, async (method) => {
    if (method === "rust.profile-usage") return usageOf(board);
    if (method === "queue.ui-snapshot") return board;
    if (method === "queue.capacity-state") return capacity;
    if (method === "queue.work-storage")
      return makeStorage({
        verified: 3,
        newestAt: new Date(now - 10 * 60_000).toISOString(),
        issues: 0,
      });
    return missing();
  });
  t.after(() => freshUi.update(h("View")));
  await settle(() => freshUi.text().includes("Usage level"));
  await settle(() => !freshUi.text().includes("Newest verified backup"));
  assert.equal(freshUi.query("Open Storage"), undefined);
  assert.equal(freshUi.query("Backups are failing"), undefined);
  freshUi.update(h("View"));

  // Stale backup: shows age warning and Open Storage navigates to Storage.
  const staleAt = new Date(now - BACKUP_STALE_AFTER_MS - 30 * 60_000).toISOString();
  const staleUi = await screen(1024, async (method) => {
    if (method === "rust.profile-usage") return usageOf(board);
    if (method === "queue.ui-snapshot") return board;
    if (method === "queue.capacity-state") return capacity;
    if (method === "queue.work-storage")
      return makeStorage({ verified: 1, newestAt: staleAt, issues: 0 });
    return missing();
  });
  t.after(() => staleUi.update(h("View")));
  await settle(() => staleUi.text().includes("Newest verified backup"));
  assert.match(staleUi.text(), /Newest verified backup \d+ min ago/);
  staleUi.press("Open Storage");
  await settle(
    () =>
      tabsOf(staleUi).find((tab) => tab.props.accessibilityLabel === "Storage")?.props
        .accessibilityState.selected === true,
  );
  assert.match(staleUi.text(), /Database backups: 1 verified/);
  assert.match(staleUi.text(), /Configuration backups: 2 verified/);
  staleUi.update(h("View"));

  // Missing backup: shows "No verified backup yet".
  const noBackupBoard = {
    ...board,
  };
  const missingUi = await screen(1024, async (method) => {
    if (method === "rust.profile-usage") return usageOf(noBackupBoard);
    if (method === "queue.ui-snapshot") return noBackupBoard;
    if (method === "queue.capacity-state") return capacity;
    if (method === "queue.work-storage")
      return makeStorage({ verified: 0, newestAt: null, issues: 0 });
    return missing();
  });
  t.after(() => missingUi.update(h("View")));
  await settle(() => missingUi.text().includes("No verified backup yet"));
  assert.ok(missingUi.get("Open Storage"));
  missingUi.update(h("View"));

  // Failing backup: shows "Backups are failing" alert with help text.
  const failingUi = await screen(1024, async (method) => {
    if (method === "rust.profile-usage") return usageOf(board);
    if (method === "queue.ui-snapshot") return board;
    if (method === "queue.capacity-state") return capacity;
    if (method === "queue.work-storage")
      return makeStorage({
        verified: 1,
        newestAt: new Date(now - 5 * 60_000).toISOString(),
        issues: 2,
      });
    return missing();
  });
  t.after(() => failingUi.update(h("View")));
  await settle(() => failingUi.text().includes("Backups are failing"));
  assert.equal(
    failingUi.get("Backups are failing help").props.accessibilityHint,
    "Some backups could not be verified.",
  );
  assert.ok(failingUi.get("Open Storage"));
  failingUi.update(h("View"));
});

void test("the raw QueueSettingsScreen embed keeps no standalone framing or Back control, while StandaloneSettingsScreen adds responsive insets, readable width and a themed Back control", async () => {
  const { QueueSettingsScreen, StandaloneSettingsScreen } =
    await import("../client/settings-screen");
  const { hintSettingsSection } = await import("../client/settings-hint");
  const { space } = await import("../client/design");
  const themeColors = {
    surface0: "#111318",
    surface1: "#1a1d24",
    surface2: "#252932",
    border: "#39404b",
    foreground: "#f1f3f5",
    foregroundMuted: "#a5acb8",
    accent: "#8caaff",
    accentForeground: "#101521",
    statusSuccess: "#71c99a",
    statusWarning: "#e9bc68",
    statusDanger: "#ef8282",
  };

  // Raw embed (Paseo / BB settingsSection) stays free of standalone framing and Back controls.
  const embeddedClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const embedded = mount(
    h(QueryClientProvider, {
      client: embeddedClient,
      children: h(PluginRpcProvider, {
        invoke: invokeBoard as never,
        children: h(QueueSettingsScreen as never, {
          theme: { colors: themeColors },
          layout: { compact: false },
        }),
      }),
    }),
  );
  embedded.get("Nucleus settings").props.onLayout({ nativeEvent: { layout: { width: 1024 } } });
  await settle(() => embedded.text().includes("Usage level"));
  assert.equal(embedded.query("Standalone Nucleus settings"), undefined);
  assert.equal(embedded.query("Back to board"), undefined);
  assert.equal(embedded.get("Nucleus settings").props.style.paddingHorizontal ?? 0, 0);
  embedded.update(h("View"));

  // Standalone layout (T3 web / BB panel Settings route) adds responsive horizontal insets,
  // readable content width, deep-section hints, and a compact theme-aware Back control.
  hintSettingsSection("projects");
  let backCalls = 0;
  const standaloneClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const standalone = mount(
    h(QueryClientProvider, {
      client: standaloneClient,
      children: h(PluginRpcProvider, {
        invoke: invokeBoard as never,
        children: h(StandaloneSettingsScreen as never, {
          theme: { colors: themeColors },
          layout: { compact: false },
          onBack: () => {
            backCalls++;
          },
        }),
      }),
    }),
  );
  await settle(() => standalone.get("Projects").props.accessibilityState.selected === true);

  standalone
    .get("Standalone Nucleus settings")
    .props.onLayout({ nativeEvent: { layout: { width: 390 } } });
  assert.equal(
    standalone.get("Standalone Nucleus settings").props.style.paddingHorizontal,
    space.md,
    "narrow width uses compact horizontal inset",
  );
  standalone
    .get("Standalone Nucleus settings")
    .props.onLayout({ nativeEvent: { layout: { width: 1280 } } });
  assert.equal(
    standalone.get("Standalone Nucleus settings").props.style.paddingHorizontal,
    space.lg,
    "wide width uses standard horizontal inset",
  );
  assert.equal(
    standalone.get("Standalone Nucleus settings").props.style.backgroundColor,
    themeColors.surface0,
  );

  const column = standalone.get("Nucleus settings column");
  assert.equal(
    column.props.style.maxWidth,
    780,
    "standalone layout constrains content to a readable width",
  );
  assert.equal(column.props.style.alignSelf, "center");

  const back = standalone.get("Back to board");
  assert.equal(back.props.accessibilityRole, "button");
  assert.equal(
    back.props.style.backgroundColor,
    themeColors.surface2,
    "Back control paints with the active theme",
  );
  assert.equal(
    back.props.style.flex,
    undefined,
    "Back control fits its label instead of stretching",
  );
  standalone.press("Back to board");
  assert.equal(backCalls, 1, "pressing Back returns via onBack");
  standalone.update(h("View"));
});

void test("Profiles holds the Subscriptions list beneath the profiles, with its empty and loading states", async () => {
  const ui = await screen(688, invokeBoard, true);
  await settle(() => ui.text().includes("Usage level"));
  ui.press("Profiles");
  await settle(() => ui.text().includes("No profiles yet"));
  const page = ui.get("Profiles page");
  const sections = page.children.filter((node): node is Node => typeof node !== "string");
  const labels = (function labelsOf(nodes: Node[]): string[] {
    return nodes
      .flatMap((node) => [
        node.props.accessibilityLabel,
        ...labelsOf(node.children.filter((child): child is Node => typeof child !== "string")),
      ])
      .filter((label) => label === "Stored profiles" || label === "Subscriptions");
  })(sections);
  assert.deepEqual(
    labels,
    ["Stored profiles", "Subscriptions"],
    "Subscriptions sit under the profile list",
  );
  assert.match(ui.text(), /None yet\. Add a profile first\./);
  ui.update(h("View"));

  let release!: (value: unknown) => void;
  const slow = new Promise((resolve) => {
    release = resolve;
  });
  const loading = await screen(688, async (method) =>
    method === "rust.profile-usage"
      ? usageOf(board)
      : method === "queue.ui-snapshot"
        ? slow
        : method === "queue.capacity-state"
          ? capacity
          : missing(),
  );
  loading.press("Profiles");
  await settle(() => loading.text().includes("Reading subscriptions…"));
  release(board);
  await settle(() => loading.text().includes("None yet. Add a profile first."));
  loading.update(h("View"));
});

void test("long subscription group names stay in their row with accessible controls", async () => {
  const group = "a-very-long-subscription-group-name-that-would-overrun-a-narrow-settings-column";
  const state = {
    ...board,
    canEditSettings: true,
    profiles: [
      {
        id: "p",
        name: "P",
        provider: "openai",
        model: "gpt-5",
        notes: "",
        available: true,
        problem: "",
        supportedThinking: [],
      },
    ],
    pool: [{ profileId: "p", group, enabled: true, weight: "default" }],
    availability: [{ group, unavailable: true, reason: "weekly limit", retryAt: null }],
  };
  const ui = await screen(
    390,
    async (method) =>
      method === "rust.profile-usage"
        ? usageOf(state)
        : method === "queue.ui-snapshot"
          ? state
          : method === "queue.capacity-state"
            ? capacity
            : missing(),
    true,
  );
  await settle(() => ui.text().includes("Usage level"));
  ui.press("Profiles");
  await settle(() => Boolean(ui.query(`Edit ${group}`)));
  assert.ok(ui.get(`Reset ${group}`));
  const name = ui.ofType("Text").find((node) => node.children.join("") === group)!;
  assert.equal(name.props.style.flex, 1, "the name takes the free space and wraps inside the row");
  ui.update(h("View"));
});
