import { boardProfileUsage } from "../client/web/rust-profiles";
import { uiSnapshot as contract_uiSnapshot } from "../shared/board-contracts";
import {
  workStorage as contract_workStorage,
  saveWorkStorage as contract_saveWorkStorage,
} from "../shared/board-contracts";
import { projectSettings as contract_projectSettings } from "../shared/board-contracts";
import {
  configureUsage as contract_configureUsage,
  queueControl as contract_queueControl,
  stopThreads as contract_stopThreads,
  configureProfile as contract_configureProfile,
  capacityState as contract_capacityState,
  configureCapacity as contract_configureCapacity,
  configureProjectDispatchLimit as contract_configureProjectDispatchLimit,
  createNucleusProfile as contract_createNucleusProfile,
  updateNucleusProfile as contract_updateNucleusProfile,
  listNucleusProfiles as contract_listNucleusProfiles,
  readProfileVocabulary as contract_readProfileVocabulary,
  readProfileCompatibility as contract_readProfileCompatibility,
  availabilityControl as contract_availabilityControl,
  removeNucleusProfile as contract_removeNucleusProfile,
} from "../shared/board-contracts";
import {
  plans as contract_plans,
  planGet as contract_planGet,
  planSet as contract_planSet,
} from "../shared/board-contracts";
import {
  projects as contract_projects,
  projectSetPlanner as contract_projectSetPlanner,
  projectUpsert as contract_projectUpsert,
} from "../shared/board-contracts";
import { leadBoard as contract_leadBoard } from "../shared/board-contracts";
import {
  decisionList as contract_decisionList,
  decisionGet as contract_decisionGet,
  decisionAnswer as contract_decisionAnswer,
} from "../shared/board-contracts";
import {
  laneDocumentEdit as contract_laneDocumentEdit,
  laneDocumentGet as contract_laneDocumentGet,
  laneStatus as contract_laneStatus,
} from "../shared/board-contracts";
import {
  MAX_GLOBAL_SLOTS as contract_MAX_GLOBAL_SLOTS,
  capacitySchema as contract_capacitySchema,
} from "../shared/schema/settings/capacity";
import { hostList as contract_hostList } from "../shared/board-contracts";
import {
  projectManagementPreview as contract_projectManagementPreview,
  projectManage as contract_projectManage,
  projectMerge as contract_projectMerge,
} from "../shared/board-contracts";
import {
  planEntriesSchema as contract_planEntriesSchema,
  planEntrySchema as contract_planEntrySchema,
  planningPlanSnapshotSchema as contract_planningPlanSnapshotSchema,
} from "../shared/schema/plans";
import { decisionViewSchema as contract_decisionViewSchema } from "../shared/schema/decisions";
import {
  itemGet as contract_itemGet,
  itemAssess as contract_itemAssess,
  itemDrop as contract_itemDrop,
  itemReopen as contract_itemReopen,
  itemEdit as contract_itemEdit,
  itemClosed as contract_itemClosed,
  itemPark as contract_itemPark,
} from "../shared/board-contracts";
import { BACKUP_STALE_AFTER_MS as contract_BACKUP_STALE_AFTER_MS } from "../shared/schema/backup";
import { laneViewSchema as contract_laneViewSchema } from "../shared/schema/lanes";
import { boardLeadSchema as contract_boardLeadSchema } from "../shared/schema/leads";
import { milestoneSchema as contract_milestoneSchema } from "../shared/schema/milestones";
import { projectSchema as contract_projectSchema } from "../shared/schema/projects";
import {
  capabilityLevelSchema as contract_capabilityLevelSchema,
  profileCapabilityLevels as contract_profileCapabilityLevels,
  profileWeightLevels as contract_profileWeightLevels,
  profileWeightSchema as contract_profileWeightSchema,
  usageLevels as contract_usageLevels,
} from "../shared/schema/settings/capability";
import {
  poolSchema as contract_poolSchema,
  profileSchema as contract_profileSchema,
} from "../shared/schema/settings/pool";
import { mkdtemp, rm } from "node:fs/promises";
import { join } from "node:path";
import { webcrypto } from "node:crypto";
import { JSDOM } from "jsdom";
import { test } from "node:test";
import { formatLocalDateTime } from "../shared/date-time";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { installNativeStubs, mount } from "./support/render";
import { HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS } from "./support/budgets";
import { waitFor } from "./support/fixtures";
import { createRustApi } from "../client/web/rust-api";
import { createRustAdapter } from "../client/web/rust-adapter";
import { rustProfileUsage, rustProjectArchive } from "../client/rust-contracts";
import { defineRpc } from "../shared/board-contracts";
import { profileUsage } from "../client/settings-profile-helpers";
import { activeGroupLimit } from "../shared/pool";
import { nightlyProviders } from "./support/pool-shapes";
import { z } from "zod";
import type { HostView } from "../shared/board-contracts";
import type { RustCachedCatalog } from "../client/web/rust-api";
import {
  engine,
  projectKey,
  mountProfilesPanel,
  buildBoardBundle,
} from "./support/rust-board-engine";

void test("Limits refreshes the wire dispatch at expiry and cancels obsolete deadlines", async (t) => {
  installNativeStubs();
  const { DispatchLimits } = await import("../client/limits");
  const fake = engine();
  const now = 1_800_000_000_000;
  fake.setDispatch({ usage: "high", usageUntilMs: now + 1000 });
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  t.mock.timers.enable({ apis: ["Date", "setTimeout"], now });
  const read = async () => {
    const board = await adapter.rpc(contract_uiSnapshot, {});
    assert.ok(!("unchanged" in board));
    return board;
  };
  let board = await read();
  assert.equal(board.usage.level, "high");
  let refreshes = 0;
  const h = React.createElement;
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const render = () =>
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: async () => ({}),
        children: h(DispatchLimits, {
          c: new Proxy({}, { get: () => "#123" }) as never,
          state: board,
          busy: false,
          authority: undefined,
          authorityError: null,
          retryAuthority: () => {},
          refreshBoard: async () => {
            refreshes++;
            board = await read();
            ui.update(render());
          },
          saveUsage: async () => {
            throw new Error("refused");
          },
          saveCapacity: async () => {},
          saveProjectLimit: async () => {},
        }),
      }),
    });
  const ui = mount(render());
  try {
    ui.press("Usage Maximum");
    for (let i = 0; i < 10; i++) await Promise.resolve();
    assert.match(ui.text(), /Not saved/);
    t.mock.timers.tick(999);
    assert.equal(refreshes, 0);
    t.mock.timers.tick(1);
    for (let i = 0; i < 50; i++) await Promise.resolve();
    assert.equal(refreshes, 1);
    assert.deepEqual(board.usage, {
      level: "normal",
      setLevel: "high",
      until: new Date(now + 1000).toISOString(),
      expired: true,
    });
    assert.match(ui.text(), /Normal in force/);
    assert.ok(ui.query("Usage level slider, Maximum"), "the failed draft survives the refresh");
    assert.equal(fake.reads.filter((path) => path === "GET /settings/storage").length, 0);
    fake.setDispatch({ usage: "maximum", usageUntilMs: now + 3000 });
    board = await read();
    ui.update(render());
    fake.setDispatch({ usage: "high", usageUntilMs: now + 5000 });
    board = await read();
    ui.update(render());
    t.mock.timers.tick(2000);
    assert.equal(refreshes, 1, "the replaced deadline was cancelled");
    ui.update(h(React.Fragment));
    t.mock.timers.tick(2000);
    assert.equal(refreshes, 1, "leaving Limits cancels the timer");
    ui.update(render());
    for (let i = 0; i < 50; i++) await Promise.resolve();
    assert.equal(refreshes, 2, "an elapsed cached deadline refreshes on entry");
    assert.equal(board.usage.expired, true);
  } finally {
    ui.update(h(React.Fragment));
    client.clear();
  }
});

void test("an open usage picker retains its draft across expiry and resolves on Done or Cancel", async (t) => {
  installNativeStubs();
  const { DispatchLimits } = await import("../client/limits");
  t.mock.timers.enable({ apis: ["Date", "setTimeout"], now: 1_800_000_000_000 });
  for (const action of ["Cancel", "Done", "Saving"] as const) {
    const fake = engine();
    const deadline = Date.now() + 1000;
    fake.setDispatch({ usage: "high", usageUntilMs: deadline });
    const adapter = createRustAdapter(createRustApi(fake.fetcher));
    const read = async () => {
      const result = await adapter.rpc(contract_uiSnapshot, {});
      assert.ok(!("unchanged" in result));
      return result;
    };
    let board = await read();
    const saves: Array<{ level: string; until: string | null }> = [];
    let finishSave: (() => void) | undefined;
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const h = React.createElement;
    const render = () =>
      h(QueryClientProvider, {
        client,
        children: h(PluginRpcProvider, {
          invoke: async () => ({}),
          children: h(DispatchLimits, {
            c: new Proxy({}, { get: () => "#123" }) as never,
            state: board,
            busy: false,
            authority: undefined,
            authorityError: null,
            retryAuthority: () => {},
            refreshBoard: async () => {
              board = await read();
              ui.update(render());
            },
            saveUsage: async (level, until) => {
              saves.push({ level, until });
              await new Promise<void>((resolve) => {
                finishSave = resolve;
              });
            },
            saveCapacity: async () => {},
            saveProjectLimit: async () => {},
          }),
        }),
      });
    const ui = mount(render());
    try {
      if (action === "Saving") {
        ui.press("Usage Maximum");
        t.mock.timers.tick(1000);
        for (let i = 0; i < 50; i++) await Promise.resolve();
        assert.equal(board.usage.expired, true);
        assert.ok(ui.query("Usage level slider, Maximum"), "the in-flight edit remains visible");
        finishSave?.();
        for (let i = 0; i < 10; i++) await Promise.resolve();
        assert.ok(
          ui.query("Usage level slider, Normal"),
          "the new projection applies after an in-flight save settles",
        );
      } else {
        ui.press(/^Return to Normal: until /);
        ui.press("In 3 days");
        const selected = new Date(Date.now() + 3 * 86_400_000 - 3_600_000);
        selected.setMinutes(0, 0, 0);
        selected.setHours(selected.getHours() + 1);
        const draft = formatLocalDateTime(selected.toISOString());
        assert.ok(ui.text().includes(draft));
        t.mock.timers.tick(1000);
        for (let i = 0; i < 50; i++) await Promise.resolve();
        assert.equal(board.usage.expired, true);
        assert.ok(ui.query("Pick Return to Normal"), "expiry keeps the picker open");
        assert.ok(ui.text().includes(draft), "the selected time survives");
        assert.match(ui.text(), /Normal in force/);
        ui.press(action);
        assert.equal(ui.query("Pick Return to Normal"), undefined);
        if (action === "Cancel") {
          assert.deepEqual(saves, []);
          assert.ok(ui.query("Usage level slider, Normal"));
        } else {
          assert.equal(saves.length, 1);
          const saved = saves[0];
          assert.ok(saved);
          assert.equal(saved.level, "high");
          assert.equal(saved.until, selected.toISOString());
          finishSave?.();
          for (let i = 0; i < 10; i++) await Promise.resolve();
          assert.ok(
            ui.query("Usage level slider, Normal"),
            "deferred projection applies after the save settles",
          );
        }
      }
    } finally {
      ui.update(h(React.Fragment));
      client.clear();
    }
  }
});

void test("the board snapshot carries the engine's settings and its dispatch mode", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const board = await adapter.rpc(contract_uiSnapshot, {});
  assert.ok(!("unchanged" in board));
  if ("unchanged" in board) return;
  assert.equal(board.paused, false);
  assert.equal(board.dispatchHeld, false);
  assert.equal(board.projectLimit, 2);
  assert.deepEqual(
    board.projects.map((project) => [project.key, project.name]),
    [
      [projectKey("Orbit_Main"), "Orbit"],
      ["lantern", "Lantern"],
    ],
  );
  const [firstProject] = board.projects;
  assert.ok(firstProject);
  assert.deepEqual(
    firstProject.repositories.map((repo) => repo.origin),
    ["example/orbit", "example/orbit-docs"],
  );
  assert.deepEqual(board.projectLimitOverrides, {
    [projectKey("Orbit_Main")]: 3,
    lantern: 1,
  });
  assert.deepEqual(
    board.pool.map((entry) => [entry.profileId, entry.group]),
    [["w", "team"]],
  );
  assert.deepEqual(
    fake.reads,
    [
      "GET /settings/profiles",
      "GET /settings/dispatch",
      "GET /settings/projects",
      "GET /settings/hosts",
      "GET /session",
    ],
    "the board never reads Storage",
  );
  const storage = await adapter.rpc(contract_workStorage, {});
  assert.deepEqual(
    fake.reads.slice(5),
    ["GET /settings/storage"],
    "the Storage screen reads its inventory",
  );
  assert.deepEqual(storage.backups, {
    newestAt: "2026-11-24T08:00:00Z",
    verified: 1,
    issues: 0,
  });
  assert.deepEqual(storage.configBackups, {
    newestAt: "2026-11-25T09:00:00Z",
    verified: 1,
    issues: 1,
  });
  assert.ok(board.repositoryBadges?.["/work/orbit"]);
  assert.equal(
    Object.hasOwn(board, "projectBadges"),
    false,
    "the empty nested projectBadges compatibility map is gone; the flat repositoryBadges stays",
  );
});

void test("project settings retain Rust per-project dispatch slot overrides", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const orbit = await adapter.rpc(contract_projectSettings, {
    project: projectKey("Orbit_Main"),
  });
  const lantern = await adapter.rpc(contract_projectSettings, { project: "lantern" });

  assert.deepEqual(orbit.projects[0]?.slots, { value: 2, override: 3 });
  assert.deepEqual(lantern.projects[0]?.slots, { value: 2, override: 1 });
});

void test("queue usage refuses timestamps Date.parse cannot represent", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const permissiveUsageContract = defineRpc({
    name: contract_configureUsage.name,
    input: contract_configureUsage.input.extend({
      until: z.string().nullable().optional(),
    }),
    output: contract_configureUsage.output,
  });

  await assert.rejects(
    adapter.rpc(permissiveUsageContract, {
      level: "high",
      until: "not-a-timestamp",
    }),
    /Usage expiry must be a valid date\./,
  );
  assert.deepEqual(fake.writes, []);
});

type HostList = { hosts: HostView[] };

void test("the Rust Hosts panel renders one status card on the real wire shape", async () => {
  installNativeStubs();
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const { HostsPanel } = await import("../client/hosts-settings");
  const h = React.createElement;
  const mountPanel = (list: HostList) => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const ui = mount(
      h(QueryClientProvider, {
        client,
        children: h(PluginRpcProvider, {
          invoke: (async () => ({})) as never,
          children: h((props) => props.children, {
            children: h(HostsPanel, {
              c: new Proxy({}, { get: () => "#123" }) as never,
              list,
              loading: false,
              loadError: null,
              retry: () => {},
            }),
          }),
        }),
      }),
    );
    return {
      ui,
      close: () => {
        ui.update(h(React.Fragment));
        client.clear();
      },
    };
  };

  // The real wire shape is the engine's hosts domain (`hostsView`): the active
  // endpoint and its status, plus the saved override for the next start
  // (Spec 070 ruling 17) — a differing saved endpoint shows as Next start,
  // no saved override says so, and a saved endpoint equal to the running one
  // adds no row.
  const running = "http://127.0.0.1:3773/";
  const staged = "http://127.0.0.1:4100/";
  const cases = [
    { active: running, status: "reachable", saved: staged, state: "Online", next: staged },
    { active: running, status: "unavailable", saved: staged, state: "Offline", next: staged },
    { active: staged, status: "unknown", saved: null, state: "Unknown", next: "No saved override" },
    { active: running, status: "reachable", saved: running, state: "Online", next: null },
  ] as const;
  for (const { active, status, saved, state, next } of cases) {
    fake.setHosts(saved === null ? null : { endpoint: saved, credentialRef: "T3_SYNTHETIC_KEY" }, {
      endpoint: active,
      status,
    });
    const readsBefore = fake.reads.length;
    const current = await adapter.rpc(contract_hostList, {});
    assert.deepEqual(fake.reads.slice(readsBefore), ["GET /settings/hosts"]);
    assert.deepEqual(current, {
      hosts: [
        {
          id: "t3",
          label: "T3 Code",
          endpoint: active,
          savedEndpoint: saved,
          state:
            status === "reachable" ? "online" : status === "unavailable" ? "offline" : "unknown",
        },
      ],
    });
    assert.doesNotMatch(JSON.stringify(current), /T3_SYNTHETIC_KEY/);
    const panel = mountPanel(current);
    try {
      assert.ok(panel.ui.query(`T3 Code host t3, ${state}`));
      assert.match(panel.ui.text(), /Endpoint/);
      assert.ok(panel.ui.text().includes(active), "the running endpoint is on the card");
      const details = panel.ui
        .ofType("Text")
        .filter(({ props }) => props.selectable)
        .flatMap(({ children }) => children);
      assert.deepEqual(details, next === null ? [active] : [active, next]);
      assert.equal(panel.ui.text().includes("Next start"), next !== null);
      assert.doesNotMatch(panel.ui.text(), /Default host|Remove|Heartbeat|Paseo|BB/);
    } finally {
      panel.close();
    }
  }
});

void test("Rust Settings opens and renames an adapter project on the Rust wire without an agents list", async () => {
  installNativeStubs();
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const invoke = async (method: string, input: unknown) => {
    const contract = Object.values({
      contract_decisionAnswer,
      contract_decisionGet,
      contract_decisionList,
      contract_hostList,
      contract_itemAssess,
      contract_itemClosed,
      contract_itemDrop,
      contract_itemEdit,
      contract_itemGet,
      contract_itemPark,
      contract_itemReopen,
      contract_laneDocumentEdit,
      contract_laneDocumentGet,
      contract_laneStatus,
      contract_leadBoard,
      contract_planGet,
      contract_planSet,
      contract_plans,
      contract_projectManage,
      contract_projectManagementPreview,
      contract_projectMerge,
      contract_projectSettings,
      contract_projectSetPlanner,
      contract_projectUpsert,
      contract_projects,
      contract_availabilityControl,
      contract_capacityState,
      contract_configureCapacity,
      contract_configureProfile,
      contract_configureProjectDispatchLimit,
      contract_configureUsage,
      contract_createNucleusProfile,
      contract_listNucleusProfiles,
      contract_queueControl,
      contract_readProfileCompatibility,
      contract_readProfileVocabulary,
      contract_removeNucleusProfile,
      contract_stopThreads,
      contract_updateNucleusProfile,
      contract_uiSnapshot,
      contract_saveWorkStorage,
      contract_workStorage,
      contract_BACKUP_STALE_AFTER_MS,
      contract_decisionViewSchema,
      contract_laneViewSchema,
      contract_boardLeadSchema,
      contract_milestoneSchema,
      contract_planEntriesSchema,
      contract_planEntrySchema,
      contract_planningPlanSnapshotSchema,
      contract_projectSchema,
      contract_capabilityLevelSchema,
      contract_profileCapabilityLevels,
      contract_profileWeightLevels,
      contract_profileWeightSchema,
      contract_usageLevels,
      contract_MAX_GLOBAL_SLOTS,
      contract_capacitySchema,
      contract_poolSchema,
      contract_profileSchema,
    }).find(
      (value) =>
        typeof value === "object" && value !== null && "name" in value && value.name === method,
    );
    if (!contract) throw new Error(`Unknown RPC ${method}`);
    return adapter.rpc(contract as never, input);
  };
  const h = React.createElement;
  const { QueueSettingsScreen } = await import("../client/settings-screen");
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h((props) => props.children, {
        children: h(PluginRpcProvider, {
          invoke: invoke as never,
          children: h(QueueSettingsScreen as never, {
            theme: { colors: new Proxy({}, { get: () => "#123" }) },
            layout: { compact: false, platform: "ios" },
            host: { id: "t3", label: "T3 Code" },
          }),
        }),
      }),
    }),
  );
  try {
    ui.get("Nucleus settings").props.onLayout({
      nativeEvent: { layout: { width: 1024 } },
    });
    await waitFor(
      () => Boolean(ui.query("Usage level")),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "Settings loads through the Rust adapter",
    );
    ui.press("Projects");
    await waitFor(
      () => ui.text().includes("Orbit"),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "the adapter project appears",
    );
    ui.press("Orbit");
    await waitFor(
      () => Boolean(ui.query("Project name")),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "the adapter project opens",
    );
    assert.doesNotMatch(ui.text(), /Couldn't load threads/);
    // The rename autosaves through project.upsert, and the stored project carries no owner or agents.
    ui.type("Project name", "Orbit renamed");
    const storedOrbit = z.object({
      projects: z.object({ Orbit_Main: z.looseObject({ name: z.string() }) }),
    });
    await waitFor(
      () =>
        fake.writes.some(
          (write) =>
            write.domain === "projects" &&
            storedOrbit.safeParse(write.body.value).data?.projects.Orbit_Main.name ===
              "Orbit renamed",
        ),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "the renamed adapter project is written",
    );
    const written = storedOrbit.parse(
      fake.writes.findLast((write) => write.domain === "projects")?.body.value,
    );
    assert.equal("owner" in written.projects.Orbit_Main, false);
    assert.equal("agents" in written.projects.Orbit_Main, false);
  } finally {
    ui.update(React.createElement(React.Fragment));
    client.clear();
  }
});

void test("the board identifies malformed projects and profiles without losing healthy siblings", async () => {
  const fake = engine();
  let corrupt = true;
  const fetcher: typeof fetch = async (url, init) => {
    const response = await fake.fetcher(url, init);
    const path = String(url);
    if (!corrupt || (!path.endsWith("/settings/projects") && !path.endsWith("/settings/profiles")))
      return response;
    const wire = await response.json();
    if (path.endsWith("/profiles")) {
      wire.value.profiles.push({ name: "Damaged", selection: null });
      return Response.json(wire);
    }
    const domain = wire;
    domain.settings.value.projects.broken = {
      name: "Broken",
      repositories: false,
      archived: false,
    };
    domain.settings.value.projects.renamed = {
      ...domain.settings.value.projects.lantern,
      name: "",
    };
    return Response.json(wire);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const read = async () => {
    const board = await adapter.rpc(contract_uiSnapshot, {});
    assert.ok(!("unchanged" in board));
    return board;
  };
  const board = await read();
  assert.deepEqual(
    board.projects.map((row) => row.name),
    ["Orbit", "Lantern"],
  );
  assert.deepEqual(
    board.profiles.map((row) => row.name),
    ["Worker"],
  );
  assert.match(board.error, /Project broken: repositories/);
  assert.match(board.error, /Project renamed: name/);
  assert.match(board.error, /Profile Damaged: selection/);
  await assert.rejects(adapter.rpc(rustProjectArchive, { project: "lantern", archived: true }));
  assert.equal(fake.writes.length, 0);
  fake.setSession({
    id: "planner-session",
    canEditSettings: false,
  });
  await adapter.refreshSession();
  assert.match((await read()).error, /broken|renamed/);
  corrupt = false;
  assert.equal((await read()).error, "");
});

void test("a profile write keeps the engine's fields this client does not know", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const result = await adapter.rpc(contract_configureProfile, {
    profileId: "w",
    enabled: true,
    group: "team-b",
    capability: "heavyweight",
    weight: "more",
  });
  assert.equal(result.entry?.group, "team-b");
  const write = fake.writes[0];
  assert.ok(write);
  const written = write.body.value as {
    profiles: Array<Record<string, unknown>>;
  };
  const writtenProfile = written.profiles[0];
  assert.ok(writtenProfile);
  assert.equal(writtenProfile.unrated, true);
  assert.equal(writtenProfile.providerInstanceId, "codex-1");
  assert.deepEqual(writtenProfile.selection, {
    id: "w",
    provider: "codex",
    model: "m",
    effort: "high",
    capability: "heavyweight",
    weight: "more",
  });
});

void test("shared Limits writes sparse project overrides and the two Dispatch defaults", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  await adapter.rpc(contract_uiSnapshot, {});
  const { effective, revision } = await adapter.rpc(contract_capacityState, {});
  assert.ok(revision);
  assert.equal(effective.projectLimit, 2);
  await adapter.rpc(contract_configureCapacity, {
    revision,
    heavySlots: 6,
    totalSlots: 8,
    projectLimit: 4,
  });
  for (const limit of [5, null, 0]) {
    const key = projectKey("Orbit_Main");
    await adapter.rpc(contract_configureProjectDispatchLimit, {
      projectKey: key,
      limit,
    });
    const board = await adapter.rpc(contract_uiSnapshot, {});
    assert.ok(!("unchanged" in board));
    assert.equal((await adapter.rpc(contract_capacityState, {})).effective.totalSlots, 8);
    assert.equal(board.projectLimit, 4);
    assert.deepEqual(
      board.projectLimitOverrides,
      limit === null ? { lantern: 1 } : { lantern: 1, [key]: limit },
    );
  }
  assert.ok(fake.writes.every((write) => write.domain === "dispatch"));
});

void test("Limits reads and writes the Dispatch planner model beside the slots", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const { revision } = await adapter.rpc(contract_capacityState, {});
  assert.ok(revision);
  const plannerModel = { provider: "claude", model: "claude-opus-5-5", effort: null };
  await adapter.rpc(contract_configureCapacity, { revision, plannerModel });
  const saved = await adapter.rpc(contract_capacityState, {});
  assert.deepEqual(saved.plannerModel, plannerModel);
  assert.equal(saved.effective.projectLimit, 2, "the slots stay as they were");
});

void test("two Limits tabs preserve untouched slots and refuse an edit against an older view", async () => {
  const fake = engine();
  const first = createRustAdapter(createRustApi(fake.fetcher));
  const second = createRustAdapter(createRustApi(fake.fetcher));
  const before = await second.rpc(contract_capacityState, {});
  assert.ok(before.revision);
  const initial = await first.rpc(contract_capacityState, {});
  assert.ok(initial.revision);
  await first.rpc(contract_configureCapacity, {
    revision: initial.revision,
    totalSlots: 96,
  });
  await assert.rejects(
    second.rpc(contract_configureCapacity, {
      revision: before.revision,
      projectLimit: 3,
    }),
    /limits changed/,
  );
  assert.equal(fake.writes.length, 1);
  const refreshed = await second.rpc(contract_capacityState, {});
  assert.equal(refreshed.effective.globalLimit, 96);
  assert.deepEqual([refreshed.effective.heavySlots, refreshed.effective.totalSlots], [2, 96]);
  assert.ok(refreshed.revision);
  await second.rpc(contract_configureCapacity, {
    revision: refreshed.revision,
    projectLimit: 3,
  });
  const saved = await first.rpc(contract_capacityState, {});
  assert.equal(saved.effective.globalLimit, 96);
  assert.equal(saved.effective.projectLimit, 3);
});

void test("Projects shows and clears the claimed planner when another thread is most recently verified", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const key = projectKey("Orbit_Main");
  const entry = async () => {
    const [found] = (await adapter.rpc(contract_projectSettings, { project: key })).projects;
    assert.ok(found);
    return found;
  };
  const claimed = await entry();
  assert.equal(claimed.project.planner?.agentId, "claimed-thread");
  assert.equal(claimed.plannerLive, true);
  // Through the real strict guard: the adapter no longer sends the placeholder
  // fields the Rust store never carried, so a row has neither key.
  assert.equal(Object.hasOwn(claimed, "plannerTicket"), false);
  assert.equal(Object.hasOwn(claimed, "problems"), false);
  await adapter.rpc(contract_projectSetPlanner, {
    key,
    agentId: null,
    setBy: "operator",
  });
  assert.equal((await entry()).project.planner, undefined);
});

void test("a full-length Rust project name round-trips through the board and Settings beside its sibling", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const [entry] = (await adapter.rpc(contract_projectSettings, { project: "lantern" })).projects;
  assert.ok(entry);
  const name = "x".repeat(238) + "é";
  await adapter.rpc(contract_projectUpsert, {
    key: entry.project.key,
    repositories: entry.project.repositories,
    name,
  });
  const board = await adapter.rpc(contract_uiSnapshot, {});
  assert.ok(!("unchanged" in board));
  assert.deepEqual(
    board.projects.map((project) => project.name),
    ["Orbit", name],
  );
  const settings = await adapter.rpc(contract_projectSettings, {
    project: "lantern",
  });
  assert.equal(settings.projects[0]?.project.name, name);
  await assert.rejects(
    adapter.rpc(contract_projectUpsert, {
      key: entry.project.key,
      repositories: entry.project.repositories,
      name: name + "x",
    }),
    /240 UTF-8 bytes/,
  );
  assert.equal(fake.writes.length, 1);
});

void test("project saves keep the domain and nested claim fields this client does not know", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const key = projectKey("Orbit_Main");
  const repositories = [
    { origin: "example/orbit", path: "/work/orbit" },
    { origin: "example/orbit-docs", path: "/work/orbit-docs" },
  ];
  await adapter.rpc(contract_projectUpsert, {
    key,
    name: "Orbit",
    repositories,
    primary: { origin: "example/orbit", path: "/work/orbit" },
  });
  await adapter.rpc(rustProjectArchive, { project: key, archived: true });

  const save = z.object({
    removed: z.object({ retired: z.object({ reason: z.string() }) }),
    projects: z.record(
      z.string(),
      z.object({
        claimedPlannerThreads: z.array(z.string()).optional(),
        plannerClaim: z
          .object({ thread: z.string(), occurrence: z.string(), claimSequence: z.number() })
          .optional(),
      }),
    ),
  });
  const writes = fake.writes.filter((write) => write.domain === "projects");
  assert.equal(writes.length, 2);
  for (const write of writes) {
    const value = save.parse(write.body.value);
    assert.deepEqual(value.removed, { retired: { reason: "Retired" } });
    assert.deepEqual(value.projects.Orbit_Main?.claimedPlannerThreads, [
      "claimed-thread",
      "older-thread",
    ]);
    assert.deepEqual(value.projects.Orbit_Main?.plannerClaim, {
      thread: "claimed-thread",
      occurrence: "claim-1",
      claimSequence: 7,
    });
  }
});

void test("a Storage save keeps the retention fields this client does not know", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const saved = await adapter.rpc(contract_saveWorkStorage, { placement: "barge" });
  assert.deepEqual(saved.retention, { keepNewest: 5, maxAgeDays: null });
  const write = fake.writes.find((entry) => entry.domain === "storage");
  assert.ok(write);
  const retention = z
    .object({
      retention: z.object({
        keepNewest: z.number().int().nonnegative(),
        maxAgeDays: z.number().int().nonnegative().nullable(),
        keepHourly: z.boolean(),
      }),
    })
    .parse(write.body.value).retention;
  assert.deepEqual(retention, { keepNewest: 5, maxAgeDays: null, keepHourly: true });
});

void test("the archive control writes the Projects domain and decodes current or unavailable audit", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  await adapter.rpc(contract_uiSnapshot, {});
  const auditAt = 1_796_173_500_000;
  fake.setArchives({
    Orbit_Main: {
      project: "Orbit_Main",
      action: "archive",
      actor: "alpha-planner",
      actorLabel: "Alpha planner",
      reason: "Paused after release",
      atMs: auditAt,
    },
  });
  await adapter.rpc(rustProjectArchive, {
    project: projectKey("Orbit_Main"),
    archived: true,
  });
  const projects = fake.writes.find((write) => write.domain === "projects")!.body.value as {
    projects: Record<string, { archived: boolean }>;
  };
  const storedOrbit = projects.projects.Orbit_Main;
  assert.ok(storedOrbit);
  assert.equal(storedOrbit.archived, true);
  const archivedSettings = await adapter.rpc(contract_projectSettings, {
    project: projectKey("Orbit_Main"),
  });
  assert.equal(archivedSettings.projects[0]?.archived, true);
  assert.deepEqual(archivedSettings.projects[0]?.archive, {
    actor: "alpha-planner",
    actorLabel: "Alpha planner",
    reason: "Paused after release",
    atMs: auditAt,
  });
  const lanternSettings = await adapter.rpc(contract_projectSettings, {
    project: "lantern",
  });
  assert.equal(lanternSettings.projects[0]?.archived, false);
  assert.equal(lanternSettings.projects[0]?.archive, undefined);

  // Archived project without a current archive event surfaces null instead of guessing.
  fake.setArchives({});
  const unavailableSettings = await adapter.rpc(contract_projectSettings, {
    project: projectKey("Orbit_Main"),
  });
  assert.equal(unavailableSettings.projects[0]?.archived, true);
  assert.equal(unavailableSettings.projects[0]?.archive, null);

  // A malformed archive entry fails validated decoding loudly.
  fake.setArchives({
    Orbit_Main: {
      project: "Orbit_Main",
      action: "restore" as "archive",
      actor: "alpha-planner",
      reason: "Invalid action",
      atMs: auditAt,
    },
  });
  await assert.rejects(adapter.rpc(contract_projectSettings, {}));
  fake.setArchives({});

  const board = await adapter.rpc(contract_uiSnapshot, {});
  assert.ok(
    !("unchanged" in board) && board.projects.length === 1,
    "an archived project leaves the board",
  );
});

void test("the Rust adapter ports project removal through one native resource", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  await adapter.rpc(contract_uiSnapshot, {});
  const key = projectKey("Orbit_Main");
  const preview = await adapter.rpc(contract_projectManagementPreview, { key });
  assert.equal(preview.project.name, "Orbit");
  assert.deepEqual(preview.tasks, []);
  const confirmation = {
    key,
    version: preview.project.version,
    digest: preview.digest,
    reason: "Retired",
  };
  fake.loseNextRemovalReply();
  await assert.rejects(adapter.rpc(contract_projectManage, confirmation), /removal reply lost/);
  const board = await adapter.rpc(contract_uiSnapshot, {});
  assert.ok(!("unchanged" in board) && !board.projects.some((project) => project.key === key));
  const removed = await adapter.rpc(contract_projectManage, confirmation);
  assert.deepEqual(removed, {
    key,
    reason: "Retired",
    removedAt: new Date(1_790_000_000_000).toISOString(),
    repositories: [
      { origin: "example/orbit", path: "/work/orbit" },
      { origin: "example/orbit-docs", path: "/work/orbit-docs" },
    ],
  });
  assert.deepEqual(
    fake.reads.filter((read) => read.endsWith("/removal")),
    [
      "GET /settings/projects/Orbit_Main/removal",
      "POST /settings/projects/Orbit_Main/removal",
      "POST /settings/projects/Orbit_Main/removal",
    ],
  );
});

const isArmed = (control: HTMLElement | null, armedTestID: string) =>
  control?.getAttribute("data-testid") === armedTestID;

void test("built board blocks project removal until checkout cleanup settles and the preview refreshes", async (t) => {
  const fake = engine();
  const output = await mkdtemp(join(process.env.TMPDIR!, "checkout-removal-board-"));
  t.after(() => rm(output, { recursive: true, force: true }));
  const bundle = await buildBoardBundle(output);
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1:4319/",
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  let pending = true;
  const removalPreviewDigestSchema = z.object({ digest: z.string().min(1).max(128) }).passthrough();
  const removalPostBodySchema = z
    .object({
      digest: z.string().min(1).max(128),
      reason: z.string().trim().min(1).max(80),
    })
    .strict();
  let freshRemovalDigest: string | null = null;
  let submittedRemovalBody: z.infer<typeof removalPostBodySchema> | null = null;
  let acceptedRemovalPost: { body: z.infer<typeof removalPostBodySchema>; status: number } | null =
    null;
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
    const isRemovalPath = path.endsWith("/Orbit_Main/removal");
    const isRemovalPost = isRemovalPath && init?.method === "POST";
    if (isRemovalPost) {
      submittedRemovalBody = removalPostBodySchema.parse(JSON.parse(String(init?.body)));
    }
    const response = await fake.fetcher(input, init);
    if (isRemovalPath && init?.method !== "POST" && !pending) {
      freshRemovalDigest = removalPreviewDigestSchema.parse(await response.clone().json()).digest;
    }
    if (isRemovalPost && response.ok && submittedRemovalBody) {
      acceptedRemovalPost = { body: submittedRemovalBody, status: response.status };
    }
    if (isRemovalPath && init?.method !== "POST" && pending) {
      return Response.json({
        ...(await response.json()),
        digest: "unresolved-revision",
        checkoutCleanups: [{ taskId: "retained-checkout", obligationId: 42, label: "orbit#12" }],
      });
    }
    return response;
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
  const removalDialog = () => control("Remove Orbit dialog");
  const deleteControl = () =>
    removalDialog()?.querySelector<HTMLButtonElement>('button[aria-label="Delete project"]') ??
    null;
  const finalConfirmationControl = () =>
    removalDialog()?.querySelector<HTMLElement>('[aria-label="Delete project Orbit"]') ?? null;
  const reasonControl = () =>
    removalDialog()?.querySelector<HTMLInputElement>('input[aria-label="Reason"]') ?? null;
  const ariaOnlyReady = (button: HTMLButtonElement | null) =>
    button?.getAttribute("aria-disabled") !== "true";
  const isActionable = (button: HTMLButtonElement | null): button is HTMLButtonElement =>
    Boolean(
      button?.isConnected && !button.disabled && button.getAttribute("aria-disabled") !== "true",
    );
  const isActionableConfirmation = (control: HTMLElement | null): control is HTMLElement =>
    Boolean(
      control?.isConnected &&
      !control.hasAttribute("disabled") &&
      control.getAttribute("aria-disabled") !== "true",
    );
  const nativeDisabledProbe = doc.createElement("button");
  doc.body.append(nativeDisabledProbe);
  nativeDisabledProbe.disabled = true;
  assert.equal(nativeDisabledProbe.getAttribute("aria-disabled"), null);
  assert.equal(
    ariaOnlyReady(null),
    true,
    "the previous readiness predicate accepted a missing control",
  );
  assert.equal(
    ariaOnlyReady(nativeDisabledProbe),
    true,
    "the previous readiness predicate accepted a natively disabled control",
  );
  assert.equal(
    isActionable(null),
    false,
    "the repaired readiness predicate rejects a missing control",
  );
  assert.equal(
    isActionable(nativeDisabledProbe),
    false,
    "the repaired readiness predicate rejects a natively disabled control",
  );
  nativeDisabledProbe.remove();
  const removalReads = () =>
    fake.reads.filter((read) => read.endsWith("/settings/projects/Orbit_Main/removal"));
  const fixtureState = () => {
    const dialog = removalDialog();
    const button = deleteControl();
    const confirmation = finalConfirmationControl();
    const refresh = control("Refresh open work");
    const reason = reasonControl();
    return {
      dialogConnected: Boolean(dialog?.isConnected),
      noOpenWork: Boolean(dialog?.textContent?.includes("No open work")),
      cleanupVisible: Boolean(dialog?.textContent?.includes("Checkout cleanup · orbit#12")),
      reason: reason?.isConnected ? reason.value.slice(0, 80) : null,
      refreshArmed: refresh?.getAttribute("data-testid") ?? null,
      delete: button && {
        connected: button.isConnected,
        disabled: button.disabled,
        ariaDisabled: button.getAttribute("aria-disabled"),
        armed: button.getAttribute("data-testid"),
      },
      confirmation: confirmation && {
        tagName: confirmation.tagName,
        role: confirmation.getAttribute("role"),
        connected: confirmation.isConnected,
        disabled: confirmation.hasAttribute("disabled"),
        ariaDisabled: confirmation.getAttribute("aria-disabled"),
        armed: confirmation.getAttribute("data-testid"),
      },
      freshRemovalDigest: freshRemovalDigest?.slice(0, 128) ?? null,
      submittedRemovalBody,
      acceptedRemovalPost,
      removalError: dialog?.querySelector('[role="alert"]')?.textContent?.slice(0, 120) ?? null,
      removalReads: removalReads().slice(-4),
    };
  };
  const waitForFixture = async (check: () => boolean, what: string) => {
    try {
      await waitFor(check, HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS, what);
    } catch (error) {
      const detail = error instanceof Error ? error.message.slice(0, 200) : "fixture wait failed";
      assert.fail(`${detail}; fixture=${JSON.stringify(fixtureState())}`);
    }
  };
  dom.window.eval(`(() => { ${bundle} })()`);
  await waitForFixture(() => Boolean(control("Projects, All projects")), "built board projects");
  control("Projects, All projects")?.click();
  await waitForFixture(() => Boolean(control("Project actions for Orbit")), "project actions");
  control("Project actions for Orbit")?.click();
  await waitForFixture(
    () => Boolean(control("Remove Orbit from Nucleus")),
    "project removal action",
  );
  control("Remove Orbit from Nucleus")?.click();
  await waitForFixture(
    () =>
      Boolean(doc.body.textContent?.includes("Checkout cleanup · orbit#12")) &&
      isArmed(control("Refresh open work"), "remove-project-refresh-armed"),
    "checkout cleanup visible",
  );
  const blockedDelete = deleteControl();
  assert.ok(blockedDelete?.isConnected);
  assert.equal(blockedDelete.disabled, true);
  assert.equal(blockedDelete.getAttribute("aria-disabled"), "true");
  assert.equal(blockedDelete.getAttribute("data-testid"), null);
  const reason = reasonControl();
  assert.ok(reason);
  const setValue = Object.getOwnPropertyDescriptor(
    dom.window.HTMLInputElement.prototype,
    "value",
  )?.set;
  setValue?.call(reason, "Retired");
  reason.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
  await waitForFixture(() => reasonControl()?.value === "Retired", "removal reason committed");
  assert.equal(deleteControl()?.getAttribute("aria-disabled"), "true");
  assert.ok(!fake.reads.some((read) => read.startsWith("POST ") && read.endsWith("/removal")));
  const previewReadsBeforeRefresh = removalReads().filter((read) => read.startsWith("GET ")).length;
  pending = false;
  const refreshButton = control("Refresh open work");
  assert.ok(refreshButton && isArmed(refreshButton, "remove-project-refresh-armed"));
  refreshButton.click();
  await waitForFixture(() => {
    const dialog = removalDialog();
    const currentReason = reasonControl();
    const button = deleteControl();
    return (
      removalReads().filter((read) => read.startsWith("GET ")).length > previewReadsBeforeRefresh &&
      Boolean(dialog?.isConnected && dialog.textContent?.includes("No open work")) &&
      !dialog?.textContent?.includes("Checkout cleanup · orbit#12") &&
      currentReason?.isConnected === true &&
      currentReason.value === "Retired" &&
      freshRemovalDigest !== null &&
      isActionable(button) &&
      isArmed(button, "remove-project-delete-armed")
    );
  }, "refreshed preview permits removal");
  const readyDelete = deleteControl();
  assert.ok(isActionable(readyDelete), "the current connected Delete control is actionable");
  assert.ok(
    isArmed(readyDelete, "remove-project-delete-armed"),
    "the Delete control is armed after the refreshed preview commits",
  );
  readyDelete.click();
  await waitForFixture(
    () =>
      deleteControl() === null &&
      isActionableConfirmation(finalConfirmationControl()) &&
      isArmed(finalConfirmationControl(), "remove-project-confirm-armed"),
    "final removal confirmation",
  );
  assert.deepEqual(
    removalReads(),
    ["GET /settings/projects/Orbit_Main/removal", "GET /settings/projects/Orbit_Main/removal"],
    "the first confirmation does not submit a removal",
  );
  const finalConfirmation = finalConfirmationControl();
  assert.ok(isActionableConfirmation(finalConfirmation));
  assert.ok(
    isArmed(finalConfirmation, "remove-project-confirm-armed"),
    "the final confirmation control is armed",
  );
  finalConfirmation.click();
  await waitForFixture(
    () =>
      acceptedRemovalPost !== null &&
      fake.reads.includes("POST /settings/projects/Orbit_Main/removal") &&
      removalDialog() === null,
    "successful fresh removal POST",
  );
  assert.ok(
    freshRemovalDigest,
    `the refreshed preview has a digest; fixture=${JSON.stringify(fixtureState())}`,
  );
  const expectedRemovalBody = { digest: freshRemovalDigest, reason: "Retired" };
  assert.deepEqual(
    submittedRemovalBody,
    expectedRemovalBody,
    `the submitted body carries the fresh digest and retained reason; fixture=${JSON.stringify(fixtureState())}`,
  );
  assert.deepEqual(
    acceptedRemovalPost,
    { body: expectedRemovalBody, status: 200 },
    `the fake accepted the fresh digest and retained reason; fixture=${JSON.stringify(fixtureState())}`,
  );
  assert.deepEqual(
    removalReads(),
    [
      "GET /settings/projects/Orbit_Main/removal",
      "GET /settings/projects/Orbit_Main/removal",
      "POST /settings/projects/Orbit_Main/removal",
    ],
    "the removal POST follows the refreshed preview and both confirmations",
  );
});

void test("moving a repository in the shared Projects editor reassigns it in the engine", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  await adapter.rpc(contract_uiSnapshot, {});
  const retiredProjectMergeCheck = defineRpc({
    name: "project.merge-check",
    input: z.object({ source: z.string() }),
    output: z.object({}).strict(),
  });
  const retiredRepositorySet = defineRpc({
    name: "repository.set",
    input: z.object({ repository: z.string() }),
    output: z.object({}).strict(),
  });
  await assert.rejects(
    adapter.rpc(retiredProjectMergeCheck, {
      source: projectKey("Orbit_Main"),
    }),
    /is not part of the Rust engine\./,
  );
  await assert.rejects(
    adapter.rpc(retiredRepositorySet, { repository: "example/orbit" }),
    /is not part of the Rust engine\./,
  );
  const moved = await adapter.rpc(contract_projectMerge, {
    source: projectKey("Orbit_Main"),
    target: "lantern",
    versions: { source: 1, target: 1 },
    repository: "example/orbit-docs",
    reason: "Added to Lantern in Settings",
  });
  assert.deepEqual(
    moved.project.repositories.map((repo) => repo.origin),
    ["example/lantern", "example/orbit-docs"],
  );
  assert.deepEqual(
    moved.source?.repositories.map((repo) => repo.origin),
    ["example/orbit"],
  );
  const reassign = fake.writes.find((write) => write.domain === "reassign")!.body.value as Record<
    string,
    string
  >;
  assert.deepEqual([reassign.origin, reassign.toProject], ["example/orbit-docs", "lantern"]);
  await assert.rejects(
    adapter.rpc(contract_projectUpsert, {
      key: "lantern",
      name: "Lantern",
      repositories: [{ origin: "example/new", path: "" }],
    }),
    /first dispatch/,
  );
});

void test("profile identity and pool saves persist independently through the paired settings revision", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const created = await adapter.rpc(contract_createNucleusProfile, {
    name: "Codex test",
    provider: "codex",
    model: "gpt-6-luna",
    modeId: "supervised",
    thinkingOptionId: "high",
    featureValues: { speed: "default" },
  });
  const { id } = created.profile;
  assert.notEqual(id, "w");
  const stored = (await adapter.rust.storedProfiles()).value.profiles.at(-1);
  assert.ok(stored && stored.selection.id === id);
  assert.equal(Object.hasOwn(stored, "roles"), false);
  assert.equal(Object.hasOwn(stored, "scopes"), false);
  const [saved] = await Promise.all([
    adapter.rpc(contract_updateNucleusProfile, {
      id,
      name: "Claude test",
      provider: "claude",
      model: "claude-haiku-5-5",
      modeId: "full-access",
      thinkingOptionId: "ultra",
      featureValues: { ultracode: "on" },
    }),
    adapter.rpc(contract_configureProfile, {
      profileId: id,
      group: "synthetic team",
      enabled: true,
      capability: "heavyweight",
      weight: "more",
    }),
  ]);
  const reloaded = createRustAdapter(createRustApi(fake.fetcher));
  assert.deepEqual(
    (await reloaded.rpc(contract_listNucleusProfiles, {})).profiles.at(-1),
    saved.profile,
  );
  const board = await reloaded.rpc(contract_uiSnapshot, {});
  assert.ok(!("unchanged" in board));
  assert.deepEqual(
    board.pool.find((entry) => entry.profileId === id),
    {
      profileId: id,
      group: "synthetic team",
      enabled: true,
      capability: "heavyweight",
      weight: "more",
    },
  );
  assert.deepEqual(
    fake.writes.map((write) => write.body.revision),
    ["1", "2", "3"],
  );
  assert.ok(fake.writes.every(({ domain }) => domain === "profiles"));
});

void test("Refresh takes the newest held revision and retains usable choices on failure", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  assert.equal((await adapter.rpc(contract_readProfileVocabulary, {})).cacheStatus, "pending");
  await assert.rejects(
    adapter.rpc(contract_readProfileVocabulary, { refresh: true }),
    /not published/,
  );
  const current: RustCachedCatalog = {
    status: "current",
    readAtMs: 1_790_000_000_000,
    providers: [
      { instanceId: "broken", models: "wrong shape" },
      ...nightlyProviders(),
      {
        instanceId: "other-claude",
        driver: "claudeAgent",
        enabled: true,
        status: "ready",
        models: [
          {
            slug: "legacy",
            name: null,
            capabilities: {
              optionDescriptors: [
                {
                  id: "effort",
                  type: "select",
                  currentValue: [],
                  options: [null, { id: "ultrathink" }],
                },
                { id: "bad", type: "unknown" },
              ],
            },
          },
          { slug: "no-capabilities", capabilities: null },
          { name: "Missing ID" },
        ],
      },
    ],
  };
  fake.setCatalog(current);
  const first = await adapter.rpc(contract_readProfileVocabulary, {});
  const legacy = first.providers
    .find((provider) => provider.key === "claude")
    ?.models.find((model) => model.id === "legacy");
  assert.equal(legacy?.label, "legacy");
  assert.deepEqual(legacy?.thinkingOptions, [{ id: "ultra", label: "Ultra" }]);
  assert.deepEqual(legacy?.features, []);
  assert.ok(first.providers.some(({ key }) => key === "codex"));
  const validProviders = [
    {
      instanceId: "codex",
      enabled: true,
      status: "ready",
      models: [{ slug: "replacement", name: "Replacement" }],
    },
  ];
  fake.setCatalog({
    ...current,
    readAtMs: 1_790_000_001_000,
    providers: validProviders,
  });
  const changed = await adapter.rpc(contract_readProfileVocabulary, {
    refresh: true,
  });
  assert.deepEqual(
    changed.providers[0]?.models.map(({ id, label }) => [id, label]),
    [["replacement", "Replacement"]],
  );
  assert.notEqual(first.readAt, changed.readAt);
  fake.setCatalog({ ...current, status: "stale", providers: validProviders });
  await assert.rejects(
    adapter.rpc(contract_readProfileVocabulary, { refresh: true }),
    /temporarily unavailable/,
  );
  const retained = await adapter.rpc(contract_readProfileVocabulary, {});
  assert.deepEqual(retained.providers, changed.providers);
  assert.equal(retained.cacheStatus, "stale");
  assert.ok(fake.reads.every((path) => path === "GET /profiles/catalog"));
});

void test("the shared usage strips project recorded zero and active role windows", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const zero = await adapter.rpc(rustProfileUsage, {});
  assert.deepEqual(profileUsage(zero, "w", ["w"]), {
    count: 0,
    max: 0,
    sample: 0,
  });
  fake.setUsage({
    recent: { counts: { w: 3, removed: 7 }, groups: { team: 3 }, sample: 10 },
    worker: { counts: { w: 2, removed: 7 }, groups: { team: 2 }, sample: 9 },
    reviewer: { counts: { w: 1 }, groups: { team: 1 }, sample: 1 },
    totals: { w: 12 },
    groupTotals: { team: 16 },
  });
  const active = await adapter.rpc(rustProfileUsage, {});
  assert.deepEqual(profileUsage(active, "w", ["w"]), {
    count: 3,
    max: 3,
    sample: 10,
  });
  assert.deepEqual(profileUsage(active, "w", ["w"], "worker"), {
    count: 2,
    max: 2,
    sample: 9,
  });
  assert.deepEqual(profileUsage(active, "w", ["w"], "reviewer"), {
    count: 1,
    max: 1,
    sample: 1,
  });
  assert.equal(active.assignments["profile:w"], 12);
  assert.equal(active.assignments.team, 16);
  // The mapper decides the role keys the board reads, before the wire parse can strip them.
  const mapped = boardProfileUsage(await createRustApi(fake.fetcher).profileUsage());
  assert.deepEqual(Object.keys(mapped.recentAssignmentRoles).sort(), ["reviewer", "worker"]);
});

void test("paired operator and planner Profiles show stored flags, subscriptions and usage", async (t) => {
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
      {
        name: "Reserve",
        enabled: false,
        selection: {
          id: "r",
          provider: "codex",
          model: "team-only",
          effort: null,
          capability: "worker",
          weight: "default",
        },
      },
    ],
    ["team"],
  );
  fake.setOfferedGroups({ r: "codex-team" });
  const worker = { counts: { w: 50 }, groups: { team: 50 }, sample: 50 };
  const deadline = Date.now() + 86_400_000;
  fake.setUsage({
    recent: worker,
    worker,
    reviewer: { counts: {}, groups: {}, sample: 0 },
    totals: { w: 50 },
    groupTotals: { team: 50 },
    limitedGroups: { "codex-team": deadline },
    fallbackGroups: ["codex-team"],
  });
  installNativeStubs();
  const { ProfilesPanel } = await import("../client/settings-profiles");
  const clears: unknown[] = [];
  const fetcher: typeof fetch = async (url, init) => {
    if (String(url).endsWith("/profiles/pauses/codex-team/clear")) {
      assert.equal(init?.method, "POST");
      clears.push(JSON.parse(String(init.body)));
      return Response.json({ ok: true });
    }
    return fake.fetcher(url, init);
  };
  for (const canEditSettings of [true, false]) {
    const adapter = createRustAdapter(createRustApi(fetcher));
    fake.setSession({
      id: canEditSettings ? "operator-session" : "planner-session",
      canEditSettings,
    });
    const board = await adapter.rpc(contract_uiSnapshot, {});
    assert.ok(!("unchanged" in board));
    const usage = await adapter.rpc(rustProfileUsage, {});
    const state = {
      ...board,
      ...usage,
      availability: [
        ...board.availability,
        ...usage.availability.filter(
          ({ group }) => !board.availability.some((row) => row.group === group),
        ),
      ],
    };
    assert.equal(state.canEditSettings, canEditSettings);
    assert.deepEqual(
      state.pool.map(({ enabled }) => enabled),
      [true, false],
    );
    assert.deepEqual(
      state.pool.map(({ group }) => group),
      ["team", "codex-team"],
    );
    assert.deepEqual(
      state.availability.map(({ group, unavailable }) => [group, unavailable]),
      canEditSettings
        ? [
            ["team", true],
            ["codex-team", true],
          ]
        : [
            ["codex-team", true],
            ["team", true],
          ],
    );
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const h = React.createElement;
    const ui = mount(
      h(QueryClientProvider, {
        client,
        children: h(PluginRpcProvider, {
          invoke: ((method: string, input: never) => {
            switch (method) {
              case "profile.list":
                return adapter.rpc(contract_listNucleusProfiles, input);
              case "profile.compatibility":
                return adapter.rpc(contract_readProfileCompatibility, input);
              case "profile.vocabulary":
                return adapter.rpc(contract_readProfileVocabulary, input);
              default:
                throw new Error(`Unexpected profile RPC ${method}`);
            }
          }) as never,
          children: h((props) => props.children, {
            children: h(ProfilesPanel, {
              c: new Proxy({}, { get: () => "#123" }) as never,
              compact: false,
              inset: 0,
              state,
              busy: false,
              savePool: async () => {},
              saveAvailability: async (input) => {
                await adapter.rpc(contract_availabilityControl, input);
              },
            }),
          }),
        }),
      }),
    );
    t.after(() => {
      ui.update(h(React.Fragment));
      client.clear();
    });
    assert.ok(ui.query("Worker, all roles: 50 of 50 recent assignments"));
    assert.ok(ui.query("Reserve, all roles: 0 of 50 recent assignments"));
    assert.doesNotMatch(ui.text(), /Reading subscriptions/);
    assert.equal(Boolean(ui.query("Clear codex-team pause")), canEditSettings);
    if (canEditSettings) {
      assert.match(ui.text(), /Reset unknown, clear in Profiles after topping up/);
      ui.press("Clear codex-team pause");
      await waitFor(() => clears.length === 1);
      assert.deepEqual(clears, [{ untilMs: deadline }]);
      assert.equal(ui.query("Pause codex"), undefined);
      ui.press("Edit codex-team");
      ui.press("Mark codex-team unavailable");
      await waitFor(() => fake.writes.some(({ domain }) => domain === "profiles"));
      const saved = await adapter.rust.storedProfiles();
      assert.deepEqual(saved.value.pausedGroups, ["codex-team", "team"]);
      const reserve = board.pool.find(({ profileId }) => profileId === "r");
      assert.ok(reserve);
      fake.setOfferedGroups({ r: "codex-other" });
      const updated = await adapter.rpc(contract_configureProfile, {
        ...reserve,
        weight: "more",
        groupChanged: false,
      });
      assert.equal(updated.entry?.group, "codex-other");
      const edited = await adapter.rust.storedProfiles();
      assert.equal(
        edited.value.profiles.find(({ selection }) => selection.id === "r")?.group,
        undefined,
      );
      fake.setOfferedGroups({ r: "codex-team" });
    }
    assert.equal(Boolean(ui.query("Edit Worker")), canEditSettings);
    assert.equal(
      ui.get(canEditSettings ? "Disable Worker" : "Worker: On").props.disabled,
      !canEditSettings,
    );
    assert.equal(
      ui.get(canEditSettings ? "Enable Reserve" : "Reserve: Off").props.disabled,
      !canEditSettings,
    );
  }
  assert.deepEqual(fake.planningReads(), []);
});

void test("a failed first profile read shows its error and Retry, never the empty state", async (t) => {
  const fake = engine();
  fake.setProfiles([], []);
  installNativeStubs();
  let down = true;
  const fetcher: typeof fetch = async (url, init) => {
    if (down && String(url).endsWith("/settings/profiles") && (init?.method ?? "GET") === "GET")
      return Response.json({ error: "profile store offline" }, { status: 503 });
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const board = {
    ...(await adapter.rpc(contract_uiSnapshot, {})),
    ...(await adapter.rpc(rustProfileUsage, {})),
  };
  assert.ok(!("unchanged" in board));
  const failing = createRustAdapter(createRustApi(fetcher));
  const ui = await mountProfilesPanel(t, failing, board, async () => {});
  await waitFor(
    () => ui.text().includes("Could not read profiles: profile store offline"),
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "the profile read error",
  );
  assert.doesNotMatch(ui.text(), /No profiles yet|Reading profiles…/);
  down = false;
  ui.press("Retry");
  await waitFor(
    () => ui.text().includes("No profiles yet. Add one from what your hosts can run."),
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "the empty state after a successful retry",
  );
  assert.doesNotMatch(ui.text(), /Could not read profiles/);
  assert.equal(ui.query("Retry"), undefined);
});

void test("a Settings pause keeps the operator's reason and retry time, and lifts at it", async (t) => {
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
  const wire = z.object({ value: z.record(z.string(), z.unknown()) });
  const writes: z.infer<typeof wire>[] = [];
  const fetcher: typeof fetch = async (url, init) => {
    if (String(url).endsWith("/settings/profiles") && init?.method === "PUT")
      writes.push(wire.parse(JSON.parse(String(init.body))));
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const board = {
    ...(await adapter.rpc(contract_uiSnapshot, {})),
    ...(await adapter.rpc(rustProfileUsage, {})),
  };
  assert.ok(!("unchanged" in board));
  const ui = await mountProfilesPanel(t, adapter, board, async () => {});
  const deadline = Date.now() + 86_400_000;
  ui.press("Pause team");
  ui.type("Reason", "Waiting for the plan to renew");
  ui.type("Retry at", new Date(deadline).toISOString());
  ui.press("Mark team unavailable");
  await waitFor(() => writes.length === 1);
  assert.deepEqual(writes[0]?.value.pausedGroups, ["team"]);
  assert.deepEqual(writes[0]?.value.pauseDetails, {
    team: { reason: "Waiting for the plan to renew", retryAtMs: deadline },
  });
  const reread = await adapter.rpc(contract_uiSnapshot, {});
  assert.ok(!("unchanged" in reread));
  const row = reread.availability.find(({ group }) => group === "team");
  assert.equal(row?.reason, "Waiting for the plan to renew");
  assert.equal(row?.retryAt, new Date(deadline).toISOString());
  assert.ok(activeGroupLimit(reread.availability, "team", deadline - 1));
  assert.equal(
    activeGroupLimit(reread.availability, "team", deadline + 1),
    undefined,
    "a timed pause lifts at its retry time",
  );
  await adapter.rpc(contract_availabilityControl, {
    group: "team",
    unavailable: false,
    reason: "Reset by operator",
    retryAt: null,
  });
  const resumed = await adapter.rust.storedProfiles();
  assert.deepEqual(resumed.value.pausedGroups, []);
  assert.equal(resumed.value.pauseDetails, undefined);
});

void test("the paired Profiles panel adds, edits, and duplicates using the shared controls", async (t) => {
  const fake = engine();
  const catalog: RustCachedCatalog = {
    providers: nightlyProviders(),
    status: "current",
    readAtMs: 1_790_000_000_000,
  };
  fake.setCatalog(catalog);
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const state = {
    ...(await adapter.rpc(contract_uiSnapshot, {})),
    ...(await adapter.rpc(rustProfileUsage, {})),
  };
  assert.ok(!("unchanged" in state));
  installNativeStubs();
  const h = React.createElement;
  const { ProfilesPanel } = await import("../client/settings-profiles");
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  t.after(() => client.clear());
  const vocabulary = ["nucleus", "profile-vocabulary", ""];
  client.setQueryData(vocabulary, await adapter.rpc(contract_readProfileVocabulary, {}));
  client.setQueryData(["nucleus", "profiles"], await adapter.rpc(contract_listNucleusProfiles, {}));
  const invoke = (method: string, input: never): Promise<unknown> => {
    switch (method) {
      case "profile.vocabulary":
        return adapter.rpc(contract_readProfileVocabulary, input);
      case "profile.compatibility":
        return adapter.rpc(contract_readProfileCompatibility, input);
      case "profile.list":
        return adapter.rpc(contract_listNucleusProfiles, input);
      case "profile.create":
        return adapter.rpc(contract_createNucleusProfile, input);
      case "profile.update":
        return adapter.rpc(contract_updateNucleusProfile, input);
      default:
        throw new Error(`Unexpected profile RPC ${method}`);
    }
  };
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: invoke as never,
        children: h((props) => props.children, {
          children: h(ProfilesPanel, {
            c: new Proxy({}, { get: () => "#123" }) as never,
            compact: false,
            inset: 0,
            state,
            busy: false,
            savePool: async () => {},
            saveAvailability: async () => {},
          }),
        }),
      }),
    }),
  );
  assert.ok(ui.query("Worker, all roles: 0 of 0 recent assignments"));
  assert.equal(ui.query("Coordinators"), undefined);
  ui.press("Add profile");
  ui.type("Name", "Shared profile");
  ui.press("Provider, Choose a provider");
  ui.press("Provider: Codex");
  ui.press("Model, Choose a model");
  ui.press("Model: Luna, gpt-6-luna");
  const wait = (ready: () => boolean, reason: string) =>
    waitFor(ready, HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS, reason);
  await wait(() => Boolean(ui.query("Duplicate Shared profile")), "the new profile's editor");
  assert.equal(ui.all(/^Thinking, /).length, 1);
  ui.press("Provider, Codex");
  ui.press("Provider: Claude");
  ui.press("Model, Choose a model");
  ui.press("Model: Haiku, claude-haiku-5-5");
  await wait(() => fake.writes.length === 2, "the provider and model edit");
  const list = () => adapter.rpc(contract_listNucleusProfiles, {}).then((value) => value.profiles);
  const initial = (await list()).find(({ name }) => name === "Shared profile");
  assert.ok(initial);
  assert.deepEqual([initial.provider, initial.model], ["claude", "claude-haiku-5-5"]);
  await wait(
    () =>
      client
        .getQueryData<{
          profiles: Awaited<ReturnType<typeof list>>;
        }>(["nucleus", "profiles"])
        ?.profiles.some(({ model }) => model === initial.model) === true,
    "the saved identity to reach the editor",
  );
  ui.press("Duplicate Shared profile");
  await wait(() => fake.writes.length === 3, "the duplicate to save");
  const copy = (await list()).find(({ name }) => name === "Shared profile copy");
  assert.ok(copy);
  assert.notEqual(copy.id, initial.id);
  assert.deepEqual(copy, { ...initial, id: copy.id, name: copy.name });
  await adapter.rpc(contract_updateNucleusProfile, {
    id: copy.id,
    thinkingOptionId: "ultra",
  });
  assert.deepEqual(
    (await list()).find(({ id }) => id === initial.id),
    initial,
  );

  ui.press("Reload cached providers and models");
  await wait(
    () => ui.text().includes("Reloaded the catalog T3 last published."),
    "the Reload receipt",
  );
  fake.setCatalog({ ...catalog, status: "stale" });
  ui.press("Reload cached providers and models");
  await wait(() => ui.text().includes("Reload failed"), "the Reload failure");
  assert.ok(ui.query("Model, Haiku, claude-haiku-5-5"), "the last usable options remain");
});

/** The Settings screen's RPCs, answered by the real adapter. */
function settingsRpc(adapter: ReturnType<typeof createRustAdapter>) {
  return async (method: string, input: unknown) => {
    switch (method) {
      case contract_uiSnapshot.name:
        return adapter.rpc(contract_uiSnapshot, contract_uiSnapshot.input.parse(input));
      case contract_capacityState.name:
        return adapter.rpc(contract_capacityState, contract_capacityState.input.parse(input));
      case contract_configureCapacity.name:
        return adapter.rpc(
          contract_configureCapacity,
          contract_configureCapacity.input.parse(input),
        );
      case contract_configureProjectDispatchLimit.name:
        return adapter.rpc(
          contract_configureProjectDispatchLimit,
          contract_configureProjectDispatchLimit.input.parse(input),
        );
      case contract_configureUsage.name:
        return adapter.rpc(contract_configureUsage, contract_configureUsage.input.parse(input));
      case contract_queueControl.name:
        return adapter.rpc(contract_queueControl, contract_queueControl.input.parse(input));
      case contract_stopThreads.name:
        return adapter.rpc(contract_stopThreads, contract_stopThreads.input.parse(input));
      case contract_configureProfile.name:
        return adapter.rpc(contract_configureProfile, contract_configureProfile.input.parse(input));
      case contract_availabilityControl.name:
        return adapter.rpc(
          contract_availabilityControl,
          contract_availabilityControl.input.parse(input),
        );
      case contract_createNucleusProfile.name:
        return adapter.rpc(
          contract_createNucleusProfile,
          contract_createNucleusProfile.input.parse(input),
        );
      case contract_updateNucleusProfile.name:
        return adapter.rpc(
          contract_updateNucleusProfile,
          contract_updateNucleusProfile.input.parse(input),
        );
      case contract_removeNucleusProfile.name:
        return adapter.rpc(
          contract_removeNucleusProfile,
          contract_removeNucleusProfile.input.parse(input),
        );
      case contract_listNucleusProfiles.name:
        return adapter.rpc(
          contract_listNucleusProfiles,
          contract_listNucleusProfiles.input.parse(input),
        );
      case contract_readProfileVocabulary.name:
        return adapter.rpc(
          contract_readProfileVocabulary,
          contract_readProfileVocabulary.input.parse(input),
        );
      case contract_readProfileCompatibility.name:
        return adapter.rpc(
          contract_readProfileCompatibility,
          contract_readProfileCompatibility.input.parse(input),
        );
      case contract_hostList.name:
        return adapter.rpc(contract_hostList, contract_hostList.input.parse(input));
      case contract_projectSettings.name:
        return adapter.rpc(contract_projectSettings, contract_projectSettings.input.parse(input));
      case contract_projects.name:
        return adapter.rpc(contract_projects, contract_projects.input.parse(input));
      case contract_projectUpsert.name:
        return adapter.rpc(contract_projectUpsert, contract_projectUpsert.input.parse(input));
      case contract_projectSetPlanner.name:
        return adapter.rpc(
          contract_projectSetPlanner,
          contract_projectSetPlanner.input.parse(input),
        );
      case contract_projectManagementPreview.name:
        return adapter.rpc(
          contract_projectManagementPreview,
          contract_projectManagementPreview.input.parse(input),
        );
      case contract_projectManage.name:
        return adapter.rpc(contract_projectManage, contract_projectManage.input.parse(input));
      case contract_projectMerge.name:
        return adapter.rpc(contract_projectMerge, contract_projectMerge.input.parse(input));
      case contract_workStorage.name:
        return adapter.rpc(contract_workStorage, contract_workStorage.input.parse(input));
      case contract_saveWorkStorage.name:
        return adapter.rpc(contract_saveWorkStorage, contract_saveWorkStorage.input.parse(input));
      case rustProfileUsage.name:
        return adapter.rpc(rustProfileUsage, rustProfileUsage.input.parse(input));
      case rustProjectArchive.name:
        return adapter.rpc(rustProjectArchive, rustProjectArchive.input.parse(input));
      default:
        throw new Error(`unexpected Settings RPC ${method}`);
    }
  };
}

void test("mounted Settings renders every section from captured Rust wire and saves capacity without changes", async () => {
  installNativeStubs();
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const capacity = await adapter.rpc(contract_capacityState, {});
  assert.equal("changes" in capacity, false);
  const invoke = settingsRpc(adapter);
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const h = React.createElement;
  const { QueueSettingsScreen } = await import("../client/settings-screen");
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke,
        children: h(QueueSettingsScreen, {
          theme: {
            colors: {
              surface0: "#0d1117",
              surface1: "#161b22",
              surface2: "#30363d",
              border: "#30363d",
              foreground: "#f0f6fc",
              foregroundMuted: "#8b949e",
              accent: "#1f6feb",
              accentForeground: "#ffffff",
              statusSuccess: "#3fb950",
              statusWarning: "#f0883e",
              statusDanger: "#f85149",
            },
          },
          layout: { compact: false },
        }),
      }),
    }),
  );
  try {
    await waitFor(
      () =>
        Boolean(ui.query("Usage level")) &&
        Boolean(ui.query("Total dispatch limit (slots, 2–4294967295)")),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "Dispatch limits load from captured Rust wire",
    );
    assert.equal(ui.get("Heavy dispatch limit (slots, 0–4)").props.value, "2");
    assert.equal(ui.get("Total dispatch limit (slots, 2–4294967295)").props.value, "4");

    ui.type("Total dispatch limit (slots, 2–4294967295)", "6");
    await waitFor(
      () => fake.writes.some((write) => write.domain === "dispatch"),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "Capacity write commits to /settings/dispatch",
    );
    const savedDispatch = fake.writes.find((write) => write.domain === "dispatch");
    assert.ok(savedDispatch);
    const savedValue = savedDispatch.body.value;
    assert.equal(
      typeof savedValue === "object" && savedValue !== null && "totalSlots" in savedValue
        ? savedValue.totalSlots
        : undefined,
      6,
    );
    assert.equal(
      typeof savedValue === "object" && savedValue !== null && "changes" in savedValue,
      false,
    );

    ui.press("Profiles");
    await waitFor(
      () => ui.text().includes("Worker"),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "Profiles tab renders captured Rust profile",
    );
    assert.match(ui.text(), /Worker/);

    ui.press("Projects");
    await waitFor(
      () => ui.text().includes("Orbit") && ui.text().includes("Lantern"),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "Projects tab renders captured Rust projects",
    );
    ui.press("Orbit");
    await waitFor(
      () => Boolean(ui.query("example/orbit, primary")),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "Orbit editor renders repository row",
    );
    ui.press("example/orbit, primary");
    await waitFor(
      () => Boolean(ui.query("Base branch for example/orbit")),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "Orbit base branch renders from captured Rust repository row",
    );
    assert.equal(ui.get("Base branch for example/orbit").children.join(""), "main");

    ui.press("Hosts");
    await waitFor(
      () => ui.text().includes("http://127.0.0.1:3773/"),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "Hosts tab renders captured Rust host settings",
    );

    ui.press("Storage");
    await waitFor(
      () => ui.text().includes("/e/work") && ui.text().includes("/e/scratch"),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "Storage tab renders captured Rust work and scratch roots",
    );
  } finally {
    ui.update(React.createElement(React.Fragment));
    client.clear();
  }
});

/** The native Settings screen on the real adapter and the engine's wire. */
async function mountSettings(
  t: { after: (fn: () => void) => void },
  adapter: ReturnType<typeof createRustAdapter>,
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const h = React.createElement;
  const { QueueSettingsScreen } = await import("../client/settings-screen");
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: settingsRpc(adapter),
        children: h(QueueSettingsScreen, {
          theme: {
            colors: {
              surface0: "#0d1117",
              surface1: "#161b22",
              surface2: "#30363d",
              border: "#30363d",
              foreground: "#f0f6fc",
              foregroundMuted: "#8b949e",
              accent: "#1f6feb",
              accentForeground: "#ffffff",
              statusSuccess: "#3fb950",
              statusWarning: "#f0883e",
              statusDanger: "#f85149",
            },
          },
          layout: { compact: false },
        }),
      }),
    }),
  );
  t.after(() => {
    ui.update(React.createElement(React.Fragment));
    client.clear();
  });
  return ui;
}

/** One stored profile in the group these Settings pause tests pause. */
const pauseFixtureProfile = [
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
];

const emptyUsageWindow = { counts: {}, groups: {}, sample: 0 };

void test("the built Profiles board clears a reported provider limit with its exact deadline", async (t) => {
  const fake = engine();
  fake.setProfiles(pauseFixtureProfile, []);
  const deadline = Date.now() + 86_400_000;
  const available = {
    recent: emptyUsageWindow,
    worker: emptyUsageWindow,
    reviewer: emptyUsageWindow,
    totals: {},
    groupTotals: {},
  };
  fake.setUsage({ ...available, limitedGroups: { team: deadline } });
  const output = await mkdtemp(join(process.env.TMPDIR!, "reported-limit-board-"));
  t.after(() => rm(output, { recursive: true, force: true }));
  const bundle = await buildBoardBundle(output);
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1:4319/settings",
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const clears: unknown[] = [];
  const encoder = new TextEncoder();
  let usageChanged: (() => void) | undefined;
  const fetcher: typeof fetch = async (url, init) => {
    if (String(url) === "/api/engine/theme") return Response.json({ theme: null });
    if (String(url) === "/api/engine/events")
      return new Response(
        new ReadableStream({
          start(controller) {
            controller.enqueue(encoder.encode("event: refresh\ndata: {}\n\n"));
            usageChanged = () =>
              controller.enqueue(encoder.encode("event: profile-usage\ndata: {}\n\n"));
            init?.signal?.addEventListener("abort", () => controller.close(), { once: true });
          },
        }),
      );
    if (String(url).endsWith("/profiles/pauses/team/clear")) {
      assert.equal(init?.method, "POST");
      clears.push(JSON.parse(String(init.body)));
      fake.setUsage(available);
      usageChanged?.();
      return Response.json({ ok: true });
    }
    return fake.fetcher(url, init);
  };
  Object.assign(dom.window, {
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
    () => Boolean(control("Profiles")),
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "Profiles tab",
  );
  control("Profiles")?.click();
  const label = "Clear team pause";
  await waitFor(() => Boolean(control(label)), HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS, label);
  assert.ok(
    doc.body.textContent?.includes(`Unavailable until ${new Date(deadline).toLocaleString()}`),
  );
  control(label)?.click();
  await waitFor(
    () => clears.length === 1 && !control(label),
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "the cleared group becomes available",
  );
  assert.deepEqual(clears, [{ untilMs: deadline }]);
});

void test("an expired Settings pause leaves an active provider limit and its clear control visible", async (t) => {
  installNativeStubs();
  const fake = engine();
  const expired = Date.now() - 60_000;
  fake.setProfiles(pauseFixtureProfile, ["team"], {
    team: { reason: "Waiting for the plan to renew", retryAtMs: expired },
  });
  const deadline = Date.now() + 86_400_000;
  fake.setUsage({
    recent: emptyUsageWindow,
    worker: emptyUsageWindow,
    reviewer: emptyUsageWindow,
    totals: {},
    groupTotals: {},
    limitedGroups: { team: deadline },
    fallbackGroups: ["team"],
  });
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const ui = await mountSettings(t, adapter);
  ui.press("Profiles");
  await waitFor(
    () => ui.text().includes("Reset unknown, clear in Profiles after topping up"),
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "the provider limit shows once the Settings pause has expired",
  );
  assert.ok(ui.query("Clear team pause"), "the fallback-clear control stays reachable");
  assert.doesNotMatch(ui.text(), /Waiting for the plan to renew/);
  ui.press("Edit team");
  assert.match(
    ui.text(),
    /Reason: Provider usage limit/,
    "the row names the cause still blocking the group",
  );
});

void test("a timed Settings pause resumes early and leaves the provider limit in force", async (t) => {
  installNativeStubs();
  const fake = engine();
  const settingsRetry = Date.now() + 2 * 86_400_000;
  fake.setProfiles(pauseFixtureProfile, ["team"], {
    team: { reason: "Waiting for the plan to renew", retryAtMs: settingsRetry },
  });
  fake.setUsage({
    recent: emptyUsageWindow,
    worker: emptyUsageWindow,
    reviewer: emptyUsageWindow,
    totals: {},
    groupTotals: {},
    limitedGroups: { team: Date.now() + 86_400_000 },
    fallbackGroups: ["team"],
  });
  const wire = z.object({ value: z.record(z.string(), z.unknown()) });
  const writes: z.infer<typeof wire>[] = [];
  const fetcher: typeof fetch = async (url, init) => {
    if (String(url).endsWith("/settings/profiles") && init?.method === "PUT")
      writes.push(wire.parse(JSON.parse(String(init.body))));
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const ui = await mountSettings(t, adapter);
  ui.press("Profiles");
  await waitFor(
    () => Boolean(ui.query("Resume team")),
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "a timed Settings pause offers an early resume",
  );
  assert.match(ui.text(), /Unavailable until/);
  ui.press("Resume team");
  await waitFor(
    () => writes.length === 1,
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "resuming saves the Settings pause away",
  );
  assert.deepEqual(writes[0]?.value.pausedGroups, []);
  assert.equal(writes[0]?.value.pauseDetails, undefined);
  await waitFor(
    () => ui.text().includes("Reset unknown, clear in Profiles after topping up"),
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "the provider limit still blocks after the Settings pause is resumed",
  );
  assert.ok(ui.query("Clear team pause"), "its fallback-clear control is still offered");
});

const repo = (name: string) => ({ origin: `example/${name}`, path: `/work/${name}` });

// nucleus#2114: an active project with no repositories is the native empty shape. The Settings editor and
// the board chooser both save it through project.upsert without a primary, through the adapter's guarded route.
void test("an active project with no repositories saves a rename through the Rust guard without a primary", async () => {
  const fake = engine({}, { emptyProject: true });
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const key = projectKey("harbor");

  const saved = await adapter.rpc(contract_projectUpsert, {
    key,
    name: "Harbor renamed",
    repositories: [],
  });
  assert.equal(saved.name, "Harbor renamed");
  assert.deepEqual(saved.repositories, []);
  assert.equal(contract_projectSchema.safeParse(saved).success, true);

  const writes = fake.writes.filter((write) => write.domain === "projects");
  assert.equal(writes.length, 1);
  const stored = z
    .object({ projects: z.object({ harbor: z.looseObject({ name: z.string() }) }) })
    .parse(writes[0]?.body.value);
  assert.equal(stored.projects.harbor.name, "Harbor renamed");
  assert.equal("primary" in stored.projects.harbor, false);

  const [entry] = (await adapter.rpc(contract_projectSettings, { project: key })).projects;
  assert.equal(entry?.project.name, "Harbor renamed");
  assert.deepEqual(entry?.project.repositories, []);
});

void test("the Rust guard keeps the primary rule: none for one or an empty project, required for several", async () => {
  const fake = engine({}, { emptyProject: true });
  const adapter = createRustAdapter(createRustApi(fake.fetcher));

  // One repository still saves without a primary, as the chooser and editor omit it.
  await adapter.rpc(contract_projectUpsert, {
    key: projectKey("lantern"),
    name: "Lantern",
    repositories: [repo("lantern")],
  });
  // Several repositories still need one.
  await assert.rejects(
    adapter.rpc(contract_projectUpsert, {
      key: projectKey("lantern"),
      name: "Lantern",
      repositories: [repo("lantern"), repo("lantern-docs")],
    }),
    /Primary repository is required/,
  );
  // An empty project refuses a primary it cannot have.
  await assert.rejects(
    adapter.rpc(contract_projectUpsert, {
      key: projectKey("harbor"),
      name: "Harbor",
      repositories: [],
      primary: repo("harbor"),
    }),
    /a project with none has no primary/,
  );
  // Only the one-repository save reached the engine.
  assert.equal(fake.writes.filter((write) => write.domain === "projects").length, 1);
});
