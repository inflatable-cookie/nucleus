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
  capacityBounds as contract_capacityBounds,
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
import type { PlanningPlanSnapshot as contract_PlanningPlanSnapshot } from "../shared/schema/plans";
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
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { join } from "node:path";
import { webcrypto } from "node:crypto";
import { JSDOM } from "jsdom";
import { test } from "node:test";
import { formatLocalDateTime } from "../shared/date-time";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import {
  createRustBoardTransport,
  createRustInvalidator,
  rustTaskFactsById,
} from "../client/web/rust-board";
import { withDispatchedTask } from "../shared/pipeline-board";
import { rustTaskCard } from "./support/rust-task-card";
import { useNativeStubs, mount } from "./support/render";
import { waitFor, HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS } from "./support/budgets";

import { createRustApi, namedProfile } from "../client/web/rust-api";
import { createRustAdapter } from "../client/web/rust-adapter";
import { readProjectScope, writeProjectScope } from "../shared/project-scope";
import { listenForPlanningIssues, listenForPlanningProgress } from "../client/web/rust-planning";
import {
  rustPlanningProjects,
  rustProfileUsage,
  rustProjectArchive,
} from "../client/rust-contracts";
import { defineRpc } from "../shared/board-contracts";
import { profileUsage } from "../client/settings-profile-helpers";
import { activeGroupLimit } from "../shared/pool";
import type { PoolEntry } from "../shared/schema/settings/pool";
import type { UiQueueState } from "../shared/board-contracts";
import type { Colors } from "../client/design";
import { nightlyProviders } from "./support/pool-shapes";
import { z } from "zod";
import type { HostView } from "../shared/board-contracts";
type HostList = { hosts: HostView[] };

const projectKey = (id: string) =>
  /^[a-z][a-z0-9]*(?:-[a-z0-9]+)*$/.test(id) && !id.startsWith("rust-id-")
    ? id
    : "rust-id-" +
      Array.from(id, (char) => char.charCodeAt(0).toString(16).padStart(2, "0")).join("");
import type {
  RustCachedCatalog,
  RustLane,
  RustBrowserSession,
  RustProfileUsage,
} from "../client/web/rust-api";

/**
 * The Rust engine's board adapter (Spec 070 ruling 4): the shared screens'
 * contracts answered from the engine's paired API. The fake below speaks the
 * engine's wire shapes (`engine/crates/nucleus-service/src/web/settings.rs`),
 * including a field this client does not know, and records every write.
 */

function engine(laneByProject: Record<string, RustLane> = {}) {
  const questions = new Map<string, string>();
  let session: RustBrowserSession = {
    id: "operator-session",
    canEditSettings: true,
    planningProjects: null,
  };
  const denied = new Set<string>();
  let dispatch = {
    usage: "normal",
    usageUntilMs: null as number | null,
    heavySlots: 2,
    totalSlots: 4,
    projectDefaultSlots: 2,
    projectSlotOverrides: { Orbit_Main: 3, lantern: 1 },
    mode: "running",
  };
  let t3Settings: { endpoint: string; credentialRef: string } | null = {
    endpoint: "http://127.0.0.1:3773/",
    credentialRef: "T3",
  };
  let activeT3: {
    endpoint: string;
    status: "reachable" | "unavailable" | "unknown";
  } = { endpoint: "http://127.0.0.1:3773/", status: "reachable" };
  let profiles: Record<string, unknown> = {
    profiles: [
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
        unrated: true,
        providerInstanceId: "codex-1",
      },
    ],
    pausedGroups: [],
  };
  let offeredGroups: Record<string, string> = {};
  let projects = {
    projects: {
      Orbit_Main: {
        name: "Orbit",
        archived: false,
        plannerClaim: {
          thread: "claimed-thread",
          occurrence: "claim-1",
          // A nested claim field this client does not know, as a later engine may add.
          claimSequence: 7,
        } as { thread: string; occurrence: string; claimSequence?: number } | undefined,
        // A project field this client does not know.
        claimedPlannerThreads: ["claimed-thread", "older-thread"],
        repositories: [
          {
            origin: "example/orbit",
            path: "/work/orbit",
            base: "main",
            hostProjectTitle: "Orbit",
          },
          {
            origin: "example/orbit-docs",
            path: "/work/orbit-docs",
            base: "main",
            hostProject: "t3-orbit-docs",
          },
        ],
      },
      lantern: {
        name: "Lantern",
        archived: false,
        repositories: [
          {
            origin: "example/lantern",
            path: "/work/lantern",
            base: "main",
          },
        ],
      },
    },
    // The domain's own value carries removal receipts, which this client never writes.
    removed: { retired: { reason: "Retired" } },
  };
  let removalReceipt:
    | {
        repositories: Array<{ origin: string; path: string }>;
        removedAtMs: number;
      }
    | undefined;
  let loseRemovalReply = false;
  let catalog: RustCachedCatalog = {
    providers: null,
    readAtMs: null,
    status: "pending",
  };
  const empty = { counts: {}, groups: {}, sample: 0 };
  let usage: RustProfileUsage = {
    recent: empty,
    worker: empty,
    reviewer: empty,
    totals: {},
    groupTotals: {},
  };
  const reads: string[] = [];
  const dispositions: unknown[] = [];
  const revisions: Record<string, number> = {
    dispatch: 1,
    profiles: 1,
    projects: 1,
    storage: 1,
  };
  const writes: Array<{
    domain: string;
    body: { revision: string; value: unknown };
  }> = [];
  const snap = (value: unknown, domain: string) => ({
    value,
    revision: String(revisions[domain] ?? 1),
    configured: true,
  });
  let archives: Record<
    string,
    {
      project: string;
      action: "archive";
      actor: string;
      actorLabel?: string;
      reason: string;
      atMs: number;
    }
  > = {};
  const views: Record<string, () => unknown> = {
    dispatch: () => snap(dispatch, "dispatch"),
    profiles: () => {
      const groups = new Map(Object.entries(offeredGroups));
      if (Array.isArray(profiles.profiles)) {
        for (const entry of profiles.profiles) {
          const profile = namedProfile.parse(entry);
          const configured = profile.group ?? profile.providerInstanceId;
          if (configured) groups.set(profile.selection.id, configured);
        }
      }
      return {
        ...snap(profiles, "profiles"),
        effectiveGroups: Object.fromEntries(groups),
      };
    },
    projects: () => ({
      settings: snap(projects, "projects"),
      resolvedPlanners: { Orbit_Main: "thread-1" },
      verifiedPlanners: { Orbit_Main: ["thread-1", "claimed-thread"] },
      archives,
    }),
    hosts: () => ({
      settings: snap({ t3: t3Settings }, "hosts"),
      active: activeT3,
    }),
    storage: () => ({
      settings: snap(
        {
          enabled: true,
          workRoot: null,
          scratchRoot: null,
          logRoot: null,
          retention: {
            keepNewest: 5,
            maxAgeDays: null,
            // A retention field this client does not know, as a later engine may add.
            keepHourly: true,
          },
        },
        "storage",
      ),
      active: {
        databaseRoot: "/e/db",
        workRoot: "/e/work",
        backupRoot: "/e/backups",
        scratchRoot: "/e/scratch",
        logRoot: "/e/logs",
      },
      configBackups: {
        complete: true,
        issues: 1,
        verified: [{ id: "c1", createdAt: "2026-11-25T09:00:00Z" }],
      },
      backups: {
        complete: true,
        issues: 0,
        verified: [{ id: "b1", createdAt: "2026-11-24T08:00:00Z" }],
      },
    }),
  };
  const fetcher = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input).replace("/api/engine", "");
    assert.equal(new Headers(init?.headers).get("x-nucleus-board"), "1");
    const readView = (name: string) => {
      const read = views[name];
      if (read === undefined) throw new Error(`no fixture view named ${name}`);
      return json(read());
    };
    const json = (body: unknown) =>
      new Response(JSON.stringify(body), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    reads.push(`${init?.method ?? "GET"} ${path}`);
    if (path === "/session") return json(session);
    if (path === "/profiles/catalog") return json(catalog);
    if (path === "/profiles/usage") return json(usage);
    if (path === "/tasks") return json([]);
    if (path === "/settings/projects/Orbit_Main/clear-planner") {
      assert.equal(init?.method, "POST");
      assert.deepEqual(JSON.parse(String(init.body)), {
        revision: String(revisions.projects),
      });
      projects.projects.Orbit_Main.plannerClaim = undefined;
      revisions.projects = (revisions.projects ?? 1) + 1;
      return readView("projects");
    }
    if (path === "/settings/projects/Orbit_Main/removal") {
      const project = projects.projects.Orbit_Main;
      if (init?.method !== "POST") {
        return json({ project, digest: "confirmed-revision", tasks: [], checkoutCleanups: [] });
      }
      assert.deepEqual(JSON.parse(String(init.body)), {
        digest: "confirmed-revision",
        reason: "Retired",
      });
      if (!removalReceipt) {
        projects = { ...projects, projects: { ...projects.projects } };
        Reflect.deleteProperty(projects.projects, "Orbit_Main");
        removalReceipt = {
          repositories: project.repositories.map(({ origin, path }) => ({
            origin,
            path,
          })),
          removedAtMs: 1_790_000_000_000,
        };
        if (loseRemovalReply) throw new TypeError("removal reply lost");
      }
      return json(removalReceipt);
    }
    if (path === "/settings/projects/reassign") {
      const body = JSON.parse(String(init?.body)) as {
        revision: string;
        origin: string;
        toProject: string;
      };
      writes.push({
        domain: "reassign",
        body: { revision: body.revision, value: body },
      });
      type FixtureRepository = {
        origin: string;
        path: string;
        base: string;
        hostProject?: string;
        hostProjectTitle?: string;
      };
      const all: Record<string, { repositories: FixtureRepository[] }> = projects.projects;
      const from = Object.values(all).find((project) =>
        project.repositories.some((repo) => repo.origin === body.origin),
      )!;
      const repo = from.repositories.find((candidate) => candidate.origin === body.origin)!;
      from.repositories = from.repositories.filter((candidate) => candidate !== repo);
      const destination = all[body.toProject];
      assert.ok(destination);
      destination.repositories.push(repo);
      revisions.projects = (revisions.projects ?? 1) + 1;
      return readView("projects");
    }
    const domain = /^\/settings\/(\w+)$/.exec(path)?.[1];
    if (domain && init?.method === "PUT") {
      const body = JSON.parse(String(init.body)) as {
        revision: string;
        value: never;
      };
      if (Number(body.revision) !== revisions[domain]) {
        return new Response(JSON.stringify({ error: { message: "Revision changed" } }), {
          status: 409,
        });
      }
      writes.push({ domain, body });
      if (domain === "projects") projects = body.value;
      if (domain === "dispatch") dispatch = body.value;
      if (domain === "profiles") profiles = body.value;
      if (domain === "projects") projects = body.value;
      revisions[domain] = (revisions[domain] ?? 1) + 1;
    }
    if (domain) return readView(domain);
    const [, project, collection] =
      /^\/planning\/([^/]+)\/(plan|items|decisions|milestones)$/.exec(path.split("?")[0] ?? "") ??
      [];
    if (
      project &&
      (denied.has(project) ||
        (session.planningProjects !== null && !session.planningProjects.includes(project)))
    ) {
      return Response.json(
        { error: "controller is not authorized for this project" },
        { status: 403 },
      );
    }
    const [, laneProject, laneKey, laneAction] =
      /^\/planning\/([^/]+)\/lanes\/([^/]+)(?:\/(status))?$/.exec(path) ?? [];
    if (laneProject && laneKey && laneByProject[laneProject]?.key === laneKey) {
      const lane = laneByProject[laneProject];
      const input = JSON.parse(String(init?.body));
      if (init?.method === "PUT" && !laneAction) {
        if (input.version !== lane.version) {
          return Response.json({ error: "Lane version changed" }, { status: 409 });
        }
        lane.version++;
        lane.document = input.document;
        return json(lane);
      }
      if (init?.method === "POST" && laneAction === "status") {
        dispositions.push(input);
        if (
          !["open", "done", "dropped"].includes(input.status) ||
          (input.status !== "open" && !input.note?.trim())
        ) {
          return Response.json({ error: "Invalid lane disposition" }, { status: 400 });
        }
        lane.status = input.status;
        lane.note = input.note;
        return json(lane);
      }
    }
    if (collection === "milestones") return json([]);
    if (collection === "plan")
      return json({
        version: 1,
        lanes: [
          {
            key: laneByProject[project ?? ""]?.key ?? "delivery",
            horizon: "now",
            doneWhen: "",
            statusNote: "In progress",
          },
        ],
        documents: [
          laneByProject[project ?? ""] ?? {
            key: "delivery",
            version: 1,
            title: "Delivery",
            aim: "Ship the change",
            document: "Fixture Markdown",
            status: "open",
          },
        ],
        idle: false,
      });
    if (collection === "items")
      return json([
        {
          id: `i-${project}`,
          kind: "lead",
          author: "planner",
          title: "An idea",
          body: "Fixture idea",
          lanes: ["delivery"],
          state: "open",
          version: 1,
          createdAtMs: 10,
        },
        {
          id: "promoted",
          kind: "papercut",
          author: "planner",
          title: "Fixed",
          body: "",
          lanes: [],
          state: "promoted",
          taskId: "finished",
          taskLinks: ["finished"],
          createdAtMs: 100,
          updatedAtMs: 200,
          version: 17,
        },
      ]);
    if (collection === "decisions")
      return json([
        {
          id: `d-${project}`,
          projectId: project,
          author: "planner",
          question: questions.get(project ?? "") ?? "Which path should we take?",
          createdAtMs: 1_790_000_000_000,
          options: [
            { id: "first", label: "First" },
            { id: "second", label: "Second" },
          ],
          answer: null,
        },
      ]);
    if (/^\/planning\/[^/]+\/history\/item\/[^/]+$/.test(path)) return json([]);
    if (/^\/planning\/[^/]+\/history\/lane\/[^/]+$/.test(path)) return json([]);
    return new Response(JSON.stringify({ error: { message: "no route" } }), {
      status: 404,
    });
  }) as typeof fetch;
  return {
    fetcher,
    writes,
    reads,
    setDispatch: (next: Partial<typeof dispatch>) => {
      dispatch = { ...dispatch, ...next };
    },
    denied,
    questions,
    dispositions,
    loseNextRemovalReply: () => {
      loseRemovalReply = true;
    },
    planningReads: () => reads.filter((path) => path.startsWith("GET /planning/")),
    setSession: (next: RustBrowserSession) => {
      session = next;
    },
    setProfiles: (
      next: unknown,
      pausedGroups: string[],
      pauseDetails?: Record<string, { reason: string; retryAtMs: number | null }>,
    ) => {
      profiles = { profiles: next, pausedGroups, ...(pauseDetails && { pauseDetails }) };
    },
    mode: () => dispatch.mode,
    setCatalog: (next: RustCachedCatalog) => {
      catalog = next;
    },
    setOfferedGroups: (next: Record<string, string>) => {
      offeredGroups = next;
    },
    setUsage: (next: RustProfileUsage) => {
      usage = next;
    },
    setHosts: (saved: typeof t3Settings, active: typeof activeT3) => {
      t3Settings = saved;
      activeT3 = active;
    },
    setArchives: (next: typeof archives) => {
      archives = next;
    },
  };
}

test("Limits refreshes the wire dispatch at expiry and cancels obsolete deadlines", async (t) => {
  useNativeStubs();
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

test("an open usage picker retains its draft across expiry and resolves on Done or Cancel", async (t) => {
  useNativeStubs();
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

test("the board snapshot carries the engine's settings and its dispatch mode", async () => {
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
});

test("project settings retain Rust per-project dispatch slot overrides", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const orbit = await adapter.rpc(contract_projectSettings, {
    project: projectKey("Orbit_Main"),
  });
  const lantern = await adapter.rpc(contract_projectSettings, { project: "lantern" });

  assert.deepEqual(orbit.projects[0]?.slots, { value: 2, override: 3 });
  assert.deepEqual(lantern.projects[0]?.slots, { value: 2, override: 1 });
});

test("queue usage refuses timestamps Date.parse cannot represent", async () => {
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

test("board and Planning reads finish without Storage, even when its inventory is slow or down", async () => {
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

test("Planning discovers and edits through Projects while other settings fail or stall", async () => {
  const lane: RustLane = {
    key: "delivery",
    version: 1,
    title: "Delivery",
    aim: "Ship",
    document: "Before",
    status: "open",
  };
  const fake = engine({ Orbit_Main: lane });
  fake.setSession({ id: "scoped", canEditSettings: false, planningProjects: ["Orbit_Main"] });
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
    ["Orbit"],
  );
  const plans = await adapter.rpc(contract_plans, {});
  assert.deepEqual(
    plans.map((p) => p.project),
    [projectKey("Orbit_Main")],
  );
  assert.equal((await adapter.rpc(contract_leadBoard, {})).cards[0]?.title, "An idea");
  assert.equal((await adapter.rpc(contract_decisionList, { status: "open" })).length, 1);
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
  assert.ok(!fake.reads.some((path) => path.includes("/planning/lantern/")));
  await assert.rejects(adapter.rpc(contract_uiSnapshot, {}));
  assert.ok(blocked.some((path) => path.endsWith("/settings/profiles")));
});

test("a stalled board snapshot cannot hold Planning reads and writes", async () => {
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
  test(`Planning selector renames and archives with Settings ${mode}`, async (t) => {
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
    useNativeStubs();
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
            rustBoard: () => {},
            boardTransport,
          }),
        }),
      }),
    );
    t.after(() => {
      releases.forEach((release) => release());
      ui.update(h(React.Fragment));
      client.clear();
      useNativeStubs();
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

test("the Rust Hosts panel renders one status card on the real wire shape", async () => {
  useNativeStubs();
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

test("Rust Settings opens and renames an adapter project on the Rust wire without an agents list", async () => {
  useNativeStubs();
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
      contract_capacityBounds,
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

test("the board identifies malformed projects and profiles without losing healthy siblings", async () => {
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
    id: "restricted",
    canEditSettings: false,
    planningProjects: ["lantern"],
  });
  await adapter.refreshSession();
  assert.doesNotMatch((await read()).error, /broken|renamed/);
  corrupt = false;
  assert.equal((await read()).error, "");
});

test("pause, dispatch hold and stop write the Dispatch mode the scheduler reads", async () => {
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
  useNativeStubs();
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

test("a profile write keeps the engine's fields this client does not know", async () => {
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

test("shared Limits writes sparse project overrides and the two Dispatch defaults", async () => {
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

test("Limits reads and writes the Dispatch planner model beside the slots", async () => {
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

test("two Limits tabs preserve untouched slots and refuse an edit against an older view", async () => {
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

test("retired machinery is refused by name instead of guessed", async () => {
  const adapter = createRustAdapter(createRustApi(engine().fetcher));
  const retiredRefreshCatalog = defineRpc({
    name: "queue.refresh",
    input: z.object({}).strict(),
    output: z.object({}).strict(),
  });
  await assert.rejects(adapter.rpc(retiredRefreshCatalog, {}), /is not part of the Rust engine\./);
});

test("project keys round-trip independent of the registry, including the encoding prefix", async () => {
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

test("a saved filter keeps its owner across a registry collision and a fresh board mount", async (t) => {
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
  useNativeStubs();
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
    useNativeStubs();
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

test("Projects shows and clears the claimed planner when another thread is most recently verified", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const key = projectKey("Orbit_Main");
  const entry = async () => {
    const [found] = (await adapter.rpc(contract_projectSettings, { project: key })).projects;
    assert.ok(found);
    return found;
  };
  assert.equal((await entry()).project.planner?.agentId, "claimed-thread");
  assert.equal((await entry()).plannerLive, true);
  await adapter.rpc(contract_projectSetPlanner, {
    key,
    agentId: null,
    setBy: "operator",
  });
  assert.equal((await entry()).project.planner, undefined);
});

test("a full-length Rust project name round-trips through the board and Settings beside its sibling", async () => {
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

test("the archive control writes the Projects domain and decodes current or unavailable audit", async () => {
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

test("the Rust adapter ports project removal through one native resource", async () => {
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

test("built board blocks project removal until checkout cleanup settles and the preview refreshes", async (t) => {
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

test("moving a repository in the shared Projects editor reassigns it in the engine", async () => {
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

test("profile identity and pool saves persist independently through the paired settings revision", async () => {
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

test("Refresh takes the newest held revision and retains usable choices on failure", async () => {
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

test("the shared usage strips project recorded zero and active role windows", async () => {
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

test("paired operator and planner Profiles show stored flags, subscriptions and usage", async (t) => {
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
  useNativeStubs();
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
      planningProjects: canEditSettings ? null : ["Orbit_Main"],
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

/** The board's theme colours as a test reads them: every role the same ink. */
const testColors: Colors = {
  surface0: "#fff",
  surface1: "#fff",
  surface2: "#fff",
  border: "#000",
  foreground: "#000",
  foregroundMuted: "#666",
  accent: "#00f",
  accentForeground: "#fff",
  statusSuccess: "#0a0",
  statusWarning: "#aa0",
  statusDanger: "#a00",
};

/** A Profiles panel on the real adapter: the shared screen, its RPCs, and the engine's wire. */
async function mountProfilesPanel(
  t: { after: (fn: () => void) => void },
  adapter: ReturnType<typeof createRustAdapter>,
  state: UiQueueState,
  savePool: (entry: PoolEntry, groupChanged?: boolean) => Promise<void>,
) {
  const { ProfilesPanel } = await import("../client/settings-profiles");
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const h = React.createElement;
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: async (method: string, input: unknown) => {
          switch (method) {
            case "profile.list":
              return adapter.rpc(
                contract_listNucleusProfiles,
                contract_listNucleusProfiles.input.parse(input),
              );
            case "profile.compatibility":
              return adapter.rpc(
                contract_readProfileCompatibility,
                contract_readProfileCompatibility.input.parse(input),
              );
            case "profile.vocabulary":
              return adapter.rpc(
                contract_readProfileVocabulary,
                contract_readProfileVocabulary.input.parse(input),
              );
            default:
              throw new Error(`Unexpected profile RPC ${method}`);
          }
        },
        children: h((props) => props.children, {
          children: h(ProfilesPanel, {
            c: testColors,
            compact: false,
            inset: 0,
            state,
            busy: false,
            savePool,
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
  return ui;
}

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
  useNativeStubs();
  const wire = z.object({ value: z.record(z.string(), z.unknown()) });
  const writes: z.infer<typeof wire>[] = [];
  const fetcher: typeof fetch = async (url, init) => {
    if (String(url).endsWith("/settings/profiles") && init?.method === "PUT")
      writes.push(wire.parse(JSON.parse(String(init.body))));
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const board = await adapter.rpc(contract_uiSnapshot, {});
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
  useNativeStubs();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const board = await adapter.rpc(contract_uiSnapshot, {});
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

test("Rust board loads scoped collections on entry and shares them across views", async (t) => {
  const fake = engine();
  fake.setSession({
    id: "planner-session",
    canEditSettings: false,
    planningProjects: ["Orbit_Main"],
  });
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  useNativeStubs();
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
  function Records({ view }: { view: "needs" | "planning" | "leads" | "queue" }) {
    const { state, stateQuery } = useBoardState();
    const records = useRecordQueries();
    const inbox = useInboxBoard({
      state,
      selection: [],
      boardLeads: records.boardLeads,
      leadLinks: records.leadLinks,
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
    "GET /planning/Orbit_Main/history/lane/delivery",
    "GET /planning/Orbit_Main/items",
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
    () => fake.planningReads().length === 6,
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "decisions refresh outside Needs you",
  );
  assert.deepEqual(fake.planningReads().slice(5), [
    "GET /planning/Orbit_Main/decisions?pending=true",
  ]);
  assert.equal(await adapter.refreshSession(), false);
  push({ queryKey: ["nucleus"] });
  await waitFor(
    () => fake.planningReads().length === 11,
    HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
    "reconnect refresh",
  );
  assert.deepEqual(fake.planningReads().slice(6).sort(), scopedReads);
});

test("a stored Rust plan note survives the aggregate board read in full", async () => {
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

test("Rust projections keep saved membership and show finished lane metadata", async () => {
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

test("an older completion criterion stays readable and can be corrected", async () => {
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

test("long Rust decision questions retain their full detail and their healthy siblings", async () => {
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

test("an unavailable project leaves the other project readable and clears its diagnostic on recovery", async () => {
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

test("older failed plan reads cannot replace recovered project state", async () => {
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

test("Planning rows show a project read failure and recover through retry", async (t) => {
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
  useNativeStubs();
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
      rustBoard: () => {},
      boardTransport,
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
    useNativeStubs();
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

test("built board recovers a failed project plan", async (t) => {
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

test("a failed plan refresh keeps that project's last readable plan, reported as failed, while the other project stays fresh", async () => {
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

test("a project whose first plan read fails has no kept plan to show", async () => {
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

test("authorization loss clears the kept plans, so a later failure shows none of the lost pairing's plan", async () => {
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

test("an archived project leaves the plans, and its kept plan does not return when it fails", async () => {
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

test("a late plan read cannot replace a newer result for the same project", async () => {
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

test("built board keeps a project's last plan through a delayed, then failed, refresh, disables its writes, and recovers on retry", async (t) => {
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

test("a stalled project's plan read does not hold a healthy project back: each plan publishes as its read settles", async () => {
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

test("built board shows a healthy project's plan while another project's first plan read is still held, then the held project joins", async (t) => {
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

test("Needs you uses the pending inventory and history retains older task decisions", async () => {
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

test("project-scoped decisions address the selected copy and ambiguous bare IDs refuse", async () => {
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

test("lane detail reads the full stored Markdown and edits use the native byte limit", async () => {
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

test("planning detail reads the requested revision from the scoped store history", async () => {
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

test("current lane metadata follows the matching stored revision on read and save", async () => {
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

void test("a lane's last activity is its newest engine history entry", async () => {
  const lane: RustLane = {
    key: "delivery",
    version: 1,
    title: "Delivery",
    aim: "Ship",
    document: "Before",
    status: "open",
  };
  const fake = engine({ lantern: lane });
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    if (path.endsWith("/planning/lantern/history/lane/delivery")) {
      return Response.json([
        { sequence: 1, actor: "planner", atMs: 1000, action: "put", snapshot: lane },
        { sequence: 2, actor: "editor", atMs: 5000, action: "put", snapshot: lane },
        { sequence: 3, actor: "planner", atMs: 3000, action: "status", snapshot: lane },
      ]);
    }
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const plans = await adapter.rpc(contract_plans, {});
  const laneView = plans
    .find((plan) => plan.project === "lantern")
    ?.laneViews?.find((view) => view.key === "delivery");
  assert.equal(laneView?.lastActivityAt, new Date(5000).toISOString());
});

test("unreadable planning records leave healthy siblings readable in lists and detail", async () => {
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
    } else if (path.endsWith("/items")) {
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

test("a board click and action address the selected project's colliding decision and items", async (t) => {
  const fake = engine();
  const answers = new Map<string, string>();
  const dropped = new Map<string, { reason: string | null; disposition: string }>();
  const parked = new Set<string>();
  const assessments: unknown[] = [];
  const calls: string[] = [];
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    const match =
      /\/planning\/([^/]+)\/(decisions|items)(?:\/(shared|cut)\/(answer|drop|park|assess))?(?:\?pending=true)?$/.exec(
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
    return Response.json(match[4] ? cut : [item, cut]);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  useNativeStubs();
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
          }),
        }),
      }),
    }),
  );
  t.after(() => {
    ui.update(h(React.Fragment));
    client.clear();
    useNativeStubs();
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

test("a fresh Rust board opens promoted and dropped items from the Closed filter", async (t) => {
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
    if (path === "/api/engine/planning/lantern/items") {
      const response = await fake.fetcher(url, init);
      const items = (await response.json()) as unknown[];
      return Response.json([
        ...items,
        dropped
          ? droppedCut
          : { ...droppedCut, state: "open", disposition: undefined, reason: null, version: 31 },
      ]);
    }
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  useNativeStubs();
  const { MainSurface } = await import("../client/queue");
  const { bindBoardShell } = await import("../client/shell");
  const web = await import("../client/web/shell");
  bindBoardShell({ ...web, Icon: () => null });
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  // The promoted papercuts' task is loaded and finished, so they read in Closed only.
  client.setQueryData(
    ["rust-board", "list"],
    [rustTaskCard("finished", "done", "finished", "example/lantern")],
  );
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
            rustBoard: createRustInvalidator(client),
          }),
        }),
      }),
    }),
  );
  t.after(() => {
    ui.update(h(React.Fragment));
    client.clear();
    useNativeStubs();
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
    if (path === "/api/engine/planning/lantern/items") {
      return Response.json([
        {
          id: "open-1",
          kind: "lead",
          author: "planner",
          title: "Open idea",
          body: "An open idea",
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
          body: "Being fixed",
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
          body: "Fixed",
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
  // The fixture promotions are at 200 and 300 ms; a board read just after them
  // is inside the unobserved-dispatch window.
  const justAfter = 1_000;
  // Failed or still-loading task read: the transport rejects, the board's task
  // data stays undefined, and dispatched items are retained without a task name.
  const failedTransport = createRustBoardTransport(
    async () => new Response("unavailable", { status: 500 }),
  );
  await assert.rejects(failedTransport.list(new AbortController().signal));
  assert.equal(rustTaskFactsById(undefined), null);
  assert.deepEqual(
    (await lanternCards()).flatMap((card) => {
      const lead = withDispatchedTask(card, null, justAfter);
      return lead ? [[lead.id, lead.dispatchedTask]] : [];
    }),
    [
      ["open-1", null],
      ["cut-live", null],
      ["cut-done", null],
    ],
    "unknown facts retain just-promoted items, unstamped",
  );
  assert.deepEqual(
    (await lanternCards()).flatMap((card) => {
      const lead = withDispatchedTask(card, null);
      return lead ? [lead.id] : [];
    }),
    ["open-1"],
    "unknown facts drop promoted items older than the window",
  );
  const transport = createRustBoardTransport(fetcher);
  // A loaded list that does not carry the task yet (queries refresh independently)
  // also retains it unstamped; the observed-finished task still leaves.
  const withoutLive = rustTaskFactsById(
    (await transport.list(new AbortController().signal)).filter(
      (task) => task.identity.id !== "task-live",
    ),
  );
  assert.deepEqual(
    (await lanternCards()).flatMap((card) => {
      const lead = withDispatchedTask(card, withoutLive, justAfter);
      return lead ? [[lead.id, lead.dispatchedTask]] : [];
    }),
    [
      ["open-1", null],
      ["cut-live", null],
    ],
    "missing from a loaded list retains the dispatched item unstamped",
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
    const response = await fake.fetcher(url, init);
    if (!/\/planning\/[^/]+\/items$/.test(String(url))) return response;
    // Promoted just now: an unobserved task reads dispatched only inside the window.
    const items = z.array(z.looseObject({ state: z.string() })).parse(await response.json());
    return Response.json(
      items.map((item) =>
        item.state === "promoted" ? { ...item, updatedAtMs: Date.now() } : item,
      ),
    );
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  useNativeStubs();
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
            rustBoard: createRustInvalidator(client),
            boardTransport: createRustBoardTransport(fetcher),
          }),
        }),
      }),
    }),
  );
  t.after(() => {
    ui.update(h(React.Fragment));
    client.clear();
    useNativeStubs();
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

test("the mounted Rust board counts parked leads and papercuts like their All lists", async (t) => {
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
    if (path === "/api/engine/planning/Orbit_Main/items") return Response.json(items);
    if (path === "/api/engine/planning/lantern/items") return Response.json([]);
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  useNativeStubs();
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
          }),
        }),
      }),
    }),
  );
  t.after(() => {
    ui.update(h(React.Fragment));
    client.clear();
    useNativeStubs();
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

test("the board reads, edits, and closes the selected project's lane when keys collide", async (t) => {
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
  fake.setSession({
    id: "scoped-planner-session",
    canEditSettings: false,
    planningProjects: ["Orbit_Main", "lantern", "meadow"],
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
      const owner = /\/planning\/(\w+)\/items$/.exec(path)?.[1];
      if (owner && response.ok)
        return Response.json([
          {
            id: "shared",
            author: "planner",
            kind: "lead",
            title: owner + " idea",
            body: "Work to plan",
            state: "open",
            lanes: ["Delivery_Q4"],
            createdAtMs: 10,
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

  useNativeStubs();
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
            rustBoard: createRustInvalidator(client),
          }),
        }),
      }),
    }),
  );
  t.after(() => {
    ui.update(h(React.Fragment));
    client.clear();
    useNativeStubs();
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
  await assert.rejects(
    adapter.rpc(contract_laneStatus, {
      ...missing,
      project: "lantern",
      status: "paused",
    }),
    /supports Open/,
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

test("item assessment sends the version seen to the selected project", async () => {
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

// Builds the same web bundle the engine serves, for mounting in JSDOM.
async function buildBoardBundle(output: string) {
  const { buildEngineBoard } = await (new Function(
    "return import('../scripts/build-web.mjs')",
  )() as Promise<{ buildEngineBoard(path: string): Promise<void> }>);
  await buildEngineBoard(output);
  return readFile(join(output, "app.js"), "utf8");
}

// The mounted board keeps the previous pairing out of view until the engine confirms the
// narrower session, and recovery from a failed confirmation retries instead of showing it.
async function mountedNarrowerRepairing(
  t: { after(fn: () => void): void },
  fake: ReturnType<typeof engine>,
) {
  fake.setSession({ id: "operator-session", canEditSettings: true, planningProjects: null });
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
  fake.setSession({ id: "narrow-session", canEditSettings: false, planningProjects: ["lantern"] });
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
    "narrower board shows Lantern",
  );
  assert.equal(document.querySelector('[aria-label^="Status for Orbit:"]'), null);
  assert.equal(
    fake.reads.slice(readsBefore).some((path) => path.includes("/planning/Orbit_Main/")),
    false,
  );
}

test("a project refusal settles lists until the paired session changes, and a narrower re-pairing shows only its projects", async (t) => {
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
    planningProjects: null,
  });
  assert.equal(await adapter.refreshSession(), true);
  assert.equal((await adapter.rpc(rustPlanningProjects, {})).canEditSettings, false);
  assert.deepEqual(
    (await decisions()).map(({ id }) => id),
    ["d-Orbit_Main", "d-lantern"],
  );
  // A narrower re-pairing replaces the adapter. The new /session wire alone decides what
  // the board, Planning and writes may read; the old pairing's cache plays no part.
  fake.setSession({ id: "narrow-session", canEditSettings: false, planningProjects: ["lantern"] });
  const readsBefore = fake.reads.length;
  const narrow = createRustAdapter(createRustApi(fake.fetcher));
  const board = await narrow.rpc(contract_uiSnapshot, {});
  assert.ok(!("unchanged" in board));
  assert.deepEqual(
    board.projects.map((project) => project.name),
    ["Lantern"],
  );
  assert.equal(board.canEditSettings, false);
  assert.deepEqual(
    (await narrow.rpc(contract_plans, {})).map((plan) => plan.project),
    [projectKey("lantern")],
  );
  assert.equal((await narrow.rpc(rustPlanningProjects, {})).canEditSettings, false);
  assert.ok(fake.reads.slice(readsBefore).includes("GET /session"));
  assert.equal(
    fake.reads.slice(readsBefore).some((path) => path.includes("/planning/Orbit_Main/")),
    false,
  );
  await mountedNarrowerRepairing(t, fake);
});

test("the selected item's project scopes detail, drop, reopen and assessment", async () => {
  const fake = engine();
  const writes: Array<{ path: string; body: unknown }> = [];
  const fetcher: typeof fetch = async (url, init) => {
    const path = String(url);
    const match = /\/planning\/([^/]+)\/items(?:\/shared\/(drop|reopen|assess))?$/.exec(path);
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
    if (!match[2]) return Response.json([item]);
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

test("item editing refuses ambiguous and out-of-scope records before a write", async () => {
  const fake = engine();
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  await assert.rejects(adapter.rpc(contract_itemGet, { id: "promoted" }), /ambiguous/);
  fake.setSession({
    id: "planner",
    canEditSettings: false,
    planningProjects: ["Orbit_Main"],
  });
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

test("the paired Profiles panel adds, edits, and duplicates using the shared controls", async (t) => {
  const fake = engine();
  const catalog: RustCachedCatalog = {
    providers: nightlyProviders(),
    status: "current",
    readAtMs: 1_790_000_000_000,
  };
  fake.setCatalog(catalog);
  const adapter = createRustAdapter(createRustApi(fake.fetcher));
  const state = await adapter.rpc(contract_uiSnapshot, {});
  assert.ok(!("unchanged" in state));
  useNativeStubs();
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

  ui.press("Refresh providers and models");
  await wait(() => ui.text().includes("Providers and models refreshed."), "the Refresh receipt");
  fake.setCatalog({ ...catalog, status: "stale" });
  ui.press("Refresh providers and models");
  await wait(() => ui.text().includes("Refresh failed"), "the Refresh failure");
  assert.ok(ui.query("Model, Haiku, claude-haiku-5-5"), "the last usable options remain");
});

test("Planning preserves native lane titles, aims and closing notes", async () => {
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

test("retained items preserve all valid native lane keys", async () => {
  const fake = engine();
  const lanes = Array.from({ length: 33 }, (_, index) => "lane-" + index);
  const adapter = createRustAdapter(
    createRustApi(async (url, init) => {
      const response = await fake.fetcher(url, init);
      if (!String(url).endsWith("/planning/lantern/items")) return response;
      const items = await response.json();
      items[0].lanes = lanes;
      return Response.json(items);
    }),
  );
  const leads = await adapter.rpc(contract_leadBoard, {});
  assert.deepEqual(leads.cards.find((card) => card.projectKey === "lantern")?.lanes, lanes);
});

test("reassigning the final repository leaves its source project and lanes readable", async () => {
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

test("built board acknowledges the committed plan independently of refresh and refusal", async (t) => {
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

test("plan settlement keeps canonical membership separate from finished projection", async () => {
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

test("a newer read during a plan write stays displayed while the write acknowledges its own version", async () => {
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

test("built board keeps a lane closed during editing in Finished after the save", async (t) => {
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

test("built board refreshes and saves one project while another plan read is held", async (t) => {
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

test("a committed plan wins over an overlapping read without suppressing another project", async () => {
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

test("plan acknowledgment does not wait for scope verification or publish into changed scope", async () => {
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
      fake.setSession({ id: "new-session", canEditSettings: true, planningProjects: null });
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

test("a newer plan read held across save publication is retained", async () => {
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

test("plan reads retain the newest version across a same-pairing session refresh", async () => {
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

test("plan projection reads milestone status and keeps the plan on refresh failure", async () => {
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
          waitingState: "qa_running",
          members: [{ laneKey: "Delivery", state: "active", laneStatus: "done" }],
          currentBarrier: {
            attempt: 1,
            state: "running",
            phase: "qa",
            pinSha: "abc",
            qaTaskPhase: "working",
          },
        },
      ]);
    }
    return fake.fetcher(url, init);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const result = await adapter.rpc(contract_plans, {});
  const milestone = result.find((plan) => plan.milestones?.length)?.milestones?.[0];
  assert.equal(milestone?.waitingState, "qa_running");
  assert.equal(milestone?.members[0]?.laneStatus, "done");
  assert.equal(milestone?.currentBarrier?.pinSha, "abc");
  fail = true;
  const retained = await adapter.rpc(contract_plans, {});
  assert.deepEqual(
    retained.find(
      (plan) => plan.project === result.find((item) => item.milestones?.length)?.project,
    )?.milestones,
    [],
  );
});

test("a failed or malformed milestone read leaves a cold plan visible and reports the issue", async () => {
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
  useNativeStubs();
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
      () => ui.text().includes("/e/work") && ui.text().includes("/e/backups"),
      HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS,
      "Storage tab renders captured Rust work and backup roots",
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

void test("an expired Settings pause leaves an active provider limit and its clear control visible", async (t) => {
  useNativeStubs();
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
  useNativeStubs();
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
