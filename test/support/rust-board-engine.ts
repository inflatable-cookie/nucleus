import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./board-shell";
import { mount } from "./render";
import {
  listNucleusProfiles as contract_listNucleusProfiles,
  readProfileCompatibility as contract_readProfileCompatibility,
  readProfileVocabulary as contract_readProfileVocabulary,
  availabilityControl as contract_availabilityControl,
} from "../../shared/board-contracts";
import { createRustAdapter } from "../../client/web/rust-adapter";
import { namedProfile } from "../../client/web/rust-api";
import type { Colors } from "../../client/design";
import type { PoolEntry } from "../../shared/schema/settings/pool";
import type { ProfileUsageState, UiQueueState } from "../../shared/board-contracts";
import type {
  RustBrowserSession,
  RustCachedCatalog,
  RustLane,
  RustProfileUsage,
} from "../../client/web/rust-api";
import { z } from "zod";

function isLaneStatus(value: string): value is "open" | "done" | "dropped" {
  return value === "open" || value === "done" || value === "dropped";
}

export const projectKey = (id: string) =>
  /^[a-z][a-z0-9]*(?:-[a-z0-9]+)*$/.test(id) && !id.startsWith("rust-id-")
    ? id
    : "rust-id-" +
      Array.from(id, (char) => char.charCodeAt(0).toString(16).padStart(2, "0")).join("");

/**
 * The Rust engine's board adapter (Spec 070 ruling 4): the shared screens'
 * contracts answered from the engine's paired API. The fake below speaks the
 * engine's wire shapes (`engine/crates/nucleus-service/src/web/settings.rs`),
 * including a field this client does not know, and records every write.
 */

export function engine(
  laneByProject: Record<string, RustLane> = {},
  options: { emptyProject?: boolean } = {},
) {
  const questions = new Map<string, string>();
  let session: RustBrowserSession = {
    id: "operator-session",
    canEditSettings: true,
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
      // An active project with no repositories: the engine stores no primary for it (nucleus#2114).
      ...(options.emptyProject
        ? { harbor: { name: "Harbor", archived: false, repositories: [] } }
        : null),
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
      );
      assert.ok(from);
      const repo = from.repositories.find((candidate) => candidate.origin === body.origin);
      assert.ok(repo);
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
    const [, project, collection, itemId] =
      /^\/planning\/([^/]+)\/(plan|items|item-cards|decisions|milestones)(?:\/([^/]+))?$/.exec(
        path.split("?")[0] ?? "",
      ) ?? [];
    if (project && denied.has(project)) {
      return Response.json(
        { error: "controller is not authorized for this project" },
        { status: 403 },
      );
    }
    const [, laneProject, laneKey, laneAction] =
      /^\/planning\/([^/]+)\/lanes\/([^/]+)(?:\/(status))?$/.exec(path) ?? [];
    if (laneProject && laneKey && laneByProject[laneProject]?.key === laneKey) {
      const lane = laneByProject[laneProject];
      const parsed: unknown = JSON.parse(String(init?.body));
      if (init?.method === "PUT" && !laneAction) {
        const input = z
          .object({ version: z.number(), document: z.string() })
          .passthrough()
          .parse(parsed);
        if (input.version !== lane.version) {
          return Response.json({ error: "Lane version changed" }, { status: 409 });
        }
        lane.version++;
        lane.document = input.document;
        return json(lane);
      }
      if (init?.method === "POST" && laneAction === "status") {
        const input = z
          .object({ status: z.string(), note: z.string().optional() })
          .passthrough()
          .parse(parsed);
        dispositions.push(input);
        if (!isLaneStatus(input.status) || (input.status !== "open" && !input.note?.trim())) {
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
    if (collection === "items" || collection === "item-cards") {
      const items = [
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
      ];
      if (collection === "items") {
        if (itemId) {
          const item = items.find((entry) => entry.id === decodeURIComponent(itemId));
          return item
            ? json(item)
            : Response.json({ error: "planning record missing" }, { status: 404 });
        }
        return json(items);
      }
      return json(
        items.map(({ body, author, ...card }) => {
          void author;
          return { ...card, preview: body.slice(0, 280) };
        }),
      );
    }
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

/** The board's theme colours as a test reads them: every role the same ink. */
export const testColors: Colors = {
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
export async function mountProfilesPanel(
  t: { after: (fn: () => void) => void },
  adapter: ReturnType<typeof createRustAdapter>,
  state: UiQueueState & ProfileUsageState,
  savePool: (entry: PoolEntry, groupChanged?: boolean) => Promise<void>,
) {
  const { ProfilesPanel } = await import("../../client/settings-profiles");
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

// Builds the same web bundle the engine serves, for mounting in JSDOM.
export async function buildBoardBundle(output: string) {
  const buildWeb = await (new Function(
    "return import('../../scripts/build-web.mjs')",
  )() as Promise<{ buildEngineBoard(path: string): Promise<void> }>);
  await buildWeb.buildEngineBoard(output);
  return readFile(join(output, "app.js"), "utf8");
}
