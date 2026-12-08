import type { Project } from "../shared/schema/projects";
import type { ProjectSettings, ProjectSettingsRow } from "../shared/schema/project-settings";
import { test } from "node:test";

const iconOf = (node: {
  type: string;
  props: Record<string, any>;
  children: unknown[];
}): string | undefined => {
  if (node.type === "Icon") return node.props.name;
  for (const child of node.children)
    if (typeof child !== "string") {
      const found = iconOf(child as never);
      if (found) return found;
    }
  return undefined;
};
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { mount, required, useNativeStubs, type HostNode } from "./support/render";

useNativeStubs();
const h = React.createElement;
const syntheticHome = ["", "Users", "example"].join("/");
const dark = {
  accent: "#1f6feb",
  accentForeground: "#fff",
  surface0: "#0d1117",
  surface1: "#161b22",
  surface2: "#30363d",
  border: "#30363d",
  foreground: "#f0f6fc",
  foregroundMuted: "#8b949e",
  statusSuccess: "#3fb950",
  statusWarning: "#f0883e",
  statusDanger: "#f85149",
} as never;
async function settle(probe: () => boolean, label = "screen") {
  for (const deadline = Date.now() + 3_000; Date.now() < deadline;) {
    if (probe()) return;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  assert.fail(`${label} did not settle`);
}
const textOf = (node: HostNode | string): string =>
  typeof node === "string" ? node : node.children.map(textOf).join("");
const done = (ui: { update(next: React.ReactElement): void }) => ui.update(h("View"));

type Repo = { origin: string | null; path: string };
const repo = (origin: string): Repo => ({
  origin,
  path: `/workspace/user/Dev/${origin.split("/")[1]}`,
});
function row(
  key: string,
  name: string,
  repos: Repo[],
  extra: Partial<ProjectSettingsRow> & {
    bases?: Array<string | undefined>;
    planner?: string;
  } = {},
): ProjectSettingsRow {
  const { bases, planner, ...rest } = extra;
  return {
    project: {
      key,
      name,
      version: 3,

      repositories: repos,
      primary: required(repos[0], "the first repository"),
      drain: null,
      ...(planner
        ? {
            planner: {
              agentId: planner,
              setBy: "operator",
              setAt: "2026-11-08T00:00:00.000Z",
            },
          }
        : {}),
    },
    repositories: repos.map((repository, index) => ({
      repository,
      primary: index === 0,
      base: bases?.[index],
    })),
    slots: { value: 4, override: null },
    plannerLive: planner ? true : null,
    plannerTicket: planner ? "issued" : null,
    problems: [],
    ...rest,
  };
}
const implicit = (origin: string) =>
  row(
    `repo-${Buffer.from(origin).toString("hex").padEnd(20, "0").slice(0, 20)}`,
    origin.split("/").at(1) ?? origin,
    [repo(origin)],
  );
const settingsOf = (projects: ProjectSettingsRow[]): ProjectSettings => ({
  defaultSlots: 4,
  projects,
});

type Call = [string, any];
function harness(
  initial: ProjectSettings,
  options: {
    refuse?: (method: string, input: any) => string | null;
    refreshFailure?: string;
  } = {},
) {
  const calls: Call[] = [];
  let data = initial,
    error: unknown = null,
    refreshes = 0;
  const reply = (method: string, input: any, result: unknown) => {
    calls.push([method, input]);
    const refusal = options.refuse?.(method, input);
    if (refusal) return Promise.reject(new Error(refusal));
    return Promise.resolve(result);
  };
  const projectOf = (key: string): Project =>
    data.projects.find((entry) => entry.project.key === key)!.project;
  const edit = {
    saveProject: (input: any) =>
      reply("project.upsert", input, {
        ...projectOf(input.key),
        ...input,
        version: projectOf(input.key).version + 1,
      }),
    setPlanner: (input: any) =>
      reply("project.set-planner", input, {
        ...projectOf(input.key),
        version: projectOf(input.key).version + 1,
      }),
    merge: (input: any) => {
      const source = projectOf(input.source),
        target = projectOf(input.target);
      const moving = input.repository
        ? source.repositories.filter((member) => member.origin === input.repository)
        : source.repositories;
      const rest = source.repositories.filter((member) => !moving.includes(member));
      return reply("project.merge", input, {
        project: {
          ...target,
          repositories: [...target.repositories, ...moving],
          version: input.versions.target + 1,
        },
        source: rest.length
          ? {
              ...source,
              repositories: rest,
              version: input.versions.source + 1,
            }
          : null,
        tombstone: rest.length
          ? null
          : {
              key: source.key,
              repositories: source.repositories,
              reason: input.reason,
              removedAt: "now",
            },
      });
    },
    refresh: async () => {
      refreshes++;
      if (options.refreshFailure) throw new Error(options.refreshFailure);
    },
  };
  let ui!: ReturnType<typeof mount>;
  let render!: () => React.ReactElement;
  return {
    calls,
    get refreshes() {
      return refreshes;
    },
    async mount(compact: boolean) {
      const { ProjectsSection } = await import("../client/projects-settings");
      const { PopoverHost } = await import("../client/popover");
      render = () =>
        h(
          QueryClientProvider,
          {
            client: new QueryClient({
              defaultOptions: { queries: { retry: false } },
            }),
          },
          h(PluginRpcProvider, {
            invoke: async () => assert.fail("the board reads nothing here"),
            children: h(
              PopoverHost,
              null,
              h(ProjectsSection, {
                c: dark,
                compact,
                inset: compact ? 16 : 24,
                query: { data, error, isPending: false, refetch: () => {} },
                edit: edit as never,
              }),
            ),
          }),
        );
      ui = mount(render());
      return ui;
    },
    set(next: { data?: ProjectSettings; error?: unknown }) {
      if (next.data) data = next.data;
      if ("error" in next) error = next.error;
      ui.update(render());
    },
  };
}

test("a failed project settings refresh is visible in the save status", async () => {
  const app = harness(settingsOf([row("nucleus", "Nucleus", [repo("acme/nucleus")])]), {
    refreshFailure: "settings read failed",
  });
  const ui = await app.mount(false);
  try {
    ui.press("Nucleus");
    ui.type("Project name", "Renamed");
    ui.get("Project name").props.onBlur();
    await settle(() => app.refreshes === 1 && /Refresh failed/.test(ui.text()), "refresh failure");
    assert.equal(
      ui.get("Nucleus save status").children.join(""),
      "Refresh failed",
      "the project write succeeded; only the refresh failed",
    );
    ui.press("Refresh failed help");
    await settle(() => /settings read failed/.test(ui.text()), "refresh reason");
  } finally {
    done(ui);
  }
});

test("helpers: commands split like a shell and join back", async () => {
  const { splitCommand, joinCommand } = await import("../client/project-helpers");
  assert.deepEqual(splitCommand("effigy qa"), { argv: ["effigy", "qa"] });
  assert.deepEqual(splitCommand(`  npm run "test all"  --grep 'a b' x\\ y "q\\"t" `), {
    argv: ["npm", "run", "test all", "--grep", "a b", "x y", 'q"t'],
  });
  assert.deepEqual(splitCommand(""), { argv: [] });
  assert.deepEqual(splitCommand(`""`), { argv: [""] }, "an empty quoted word is a word");
  assert.deepEqual(splitCommand(`echo "open`), {
    error: "a quote is not closed",
  });
  for (const argv of [
    ["effigy", "qa"],
    ["sh", "-c", "it's a test"],
    ["node", "--flag=a b", ""],
    [String.raw`a\b`, "$HOME"],
  ])
    assert.deepEqual(
      splitCommand(joinCommand(argv)),
      { argv },
      `round trip ${JSON.stringify(argv)}`,
    );
  assert.equal(
    joinCommand(["effigy", "qa", "--timeout=120"]),
    "effigy qa --timeout=120",
    "plain words stay bare",
  );
});

test("the empty name is held back with its reason and never sent; a repository change keeps the stored name", async () => {
  const app = harness(
    settingsOf([implicit("acme/book"), row("nucleus", "Nucleus", [repo("acme/nucleus")])]),
  );
  const ui = await app.mount(false);
  try {
    ui.press("Nucleus");
    ui.type("Project name", "  ");
    assert.equal(ui.get("Nucleus save status").children.join(""), "Not saved");
    ui.press("Not saved help");
    assert.match(ui.text(), /Name is empty/);
    ui.press("Add repository, +");
    // Only registered repositories are offered, and picking one moves it; an
    // upsert can never add a repository the engine does not know.
    assert.equal(
      ui.query("Add repository: Other…"),
      undefined,
      "no unregistered choice is offered",
    );
    ui.press("Add repository: acme/book");
    ui.press("Move acme/book into Nucleus");
    await settle(() => app.calls.length === 1, "move");
    assert.deepEqual(app.calls[0], [
      "project.merge",
      {
        source: implicit("acme/book").project.key,
        target: "nucleus",
        versions: { source: 3, target: 3 },
        repository: "acme/book",
        reason: "Added to Nucleus in Settings",
      },
    ]);
    await new Promise((resolve) => setTimeout(resolve, 50));
    assert.equal(
      ui.get("Nucleus save status").children.join(""),
      "Not saved",
      "the repository change landed, but the empty name is still held back, never Saved",
    );
    assert.equal(ui.get("Project name").props.value, "  ", "the draft name stays");
    assert.equal(ui.get("Not saved help").props.accessibilityHint, "Name is empty");
    ui.type("Project name", "Nucleus core");
    ui.get("Project name").props.onBlur();
    await settle(() => app.calls.length === 2, "valid name");
    const savedCall = required(app.calls[1], "the valid-name save");
    assert.equal(savedCall[1].name, "Nucleus core");
    assert.deepEqual(savedCall[1].repositories, [repo("acme/nucleus"), repo("acme/book")]);
    await settle(
      () => ui.query("Nucleus save status")?.children.join("") === "Saved",
      "saved once the name is valid",
    );
  } finally {
    done(ui);
  }
});

test("the Rust board can move a project's first repository on its own", async () => {
  const { MoveRepositoryConfirm } = await import("../client/project-editor/management");
  const primary = repo("acme/tools");
  const source = row("tools", "Tools", [primary, repo("acme/kit")]).project;
  let moves = 0;
  const ui = mount(
    h((props) => props.children, {
      children: h(MoveRepositoryConfirm, {
        c: dark,
        repo: primary,
        source,
        target: "Site",
        onMoveRepository: () => {
          moves += 1;
        },
        onCancel: () => {},
      }),
    }),
  );
  assert.equal(ui.query("Move all of Tools into Site"), undefined);
  ui.press("Move acme/tools into Site");
  assert.equal(moves, 1);
  done(ui);
});

test("parking is retired: Settings → Projects has no Park or Unpark", async () => {
  const app = harness(
    settingsOf([
      row("nucleus", "Nucleus", [repo("acme/nucleus")]),
      row("dormant", "Dormant", [repo("acme/dormant")]),
    ]),
  );
  const ui = await app.mount(true);
  try {
    for (const name of ["Nucleus", "Dormant"]) {
      ui.press(name);
      assert.equal(ui.query(`Park ${name}`), undefined, `${name}: no Park`);
      assert.equal(ui.query(`Unpark ${name}`), undefined, `${name}: no Unpark`);
      assert.doesNotMatch(ui.text(), /Parked/);
      ui.press(`Back to Projects`);
    }
    assert.deepEqual(
      app.calls.filter(([method]) => method === "project.park" || method === "project.unpark"),
      [],
    );
  } finally {
    done(ui);
  }
});

test("Rust Settings opens a project without requesting owner candidates or showing a planner warning", async () => {
  const data = settingsOf([
    row("suite", "Suite", [repo("acme/suite")], {
      planner: "paseo-synthetic:planner-paseo",
      plannerLive: null,
    }),
  ]);
  const never = () => new Promise<never>(() => {});
  const writes: Array<[string, unknown]> = [];
  const board = {
    revision: 1,
    connected: true,
    hostId: "t3code:synthetic",
    paused: false,
    error: "",
    quiet: true,
    activeWorkers: 0,
    unsettled: 0,
    globalLimit: 32,
    projectLimit: 4,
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
    projectCapacities: [],
    prStates: {},
    usage: { level: "normal", setLevel: "normal", until: null, expired: false },
    backup: { newestSnapshotAt: new Date().toISOString(), localError: null },
  };
  const { QueueSettingsScreen } = await import("../client/settings-screen");
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  let candidateReads = 0;
  const invoke = async (method: string, input: unknown) => {
    if (method === "queue.ui-snapshot") return board;
    if (method === "backup.list") return { snapshots: [], localError: null };
    if (method === "project.upsert") {
      writes.push([method, input]);
      const [firstProject] = data.projects;
      assert.ok(firstProject);
      return {
        ...firstProject.project,
        name: (input as { name: string }).name,
        version: 4,
      };
    }
    // The saved list answers at once, and so does the focused read of the open project.
    if (method === "project.settings") return data;
    if (method === "project.owner-candidates") {
      candidateReads++;
      throw new Error("Transport not connected (status: disconnected)");
    }
    return never();
  };
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h((props) => props.children, {
        children: h(PluginRpcProvider, {
          invoke: invoke as never,
          children: h(QueueSettingsScreen as never, {
            theme: { colors: dark },
            layout: { compact: false, platform: "ios" },
            host: { id: "t3code:synthetic", label: "T3" },
          }),
        }),
      }),
    }),
  );
  try {
    ui.get("Nucleus settings").props.onLayout({
      nativeEvent: { layout: { width: 1024 } },
    });
    await settle(() => ui.text().includes("Usage level"), "limits");
    ui.press("Projects");
    await settle(() => Boolean(ui.query("Suite")), "list renders with the Paseo host offline");
    ui.press("Suite");
    await settle(() => Boolean(ui.query("Project name")), "opened project is visible");
    assert.equal(candidateReads, 0);
    assert.doesNotMatch(ui.text(), /Couldn't load threads/);
    // The planner is shown by its saved id and is not reported gone; saved fields stay enabled.
    assert.equal(ui.text().includes("Gone"), false);
    assert.ok(ui.query("Project name"));
    assert.equal(ui.text().includes("Live status is unavailable"), false);
    // An ordinary edit saves in the same condition: the rename autosaves and the planner is not written.
    ui.type("Project name", "Suite renamed");
    await settle(() => writes.length === 1, "rename saved with the Paseo host offline");
    assert.deepEqual(writes[0], [
      "project.upsert",
      {
        key: "suite",
        name: "Suite renamed",
        repositories: [repo("acme/suite")],
      },
    ]);
  } finally {
    done(ui);
  }
});

test("Settings → Projects edits the up-to-date base toggle and pre-merge check command", async () => {
  const app = harness(settingsOf([row("acowtancy", "Acowtancy", [repo("acme/acowtancy-v2")])]));
  const ui = await app.mount(true);
  try {
    ui.press("Acowtancy");
    const toggle = ui.get("Up-to-date base");
    assert.equal(toggle.props.accessibilityRole, "switch");
    assert.equal(toggle.props.accessibilityState?.checked, false);
    assert.equal(textOf(toggle), "Off");
    assert.equal(ui.get("Pre-merge check").props.value, "");

    // Explanations live in (?) popovers.
    assert.ok(ui.query("Up-to-date base help"));
    assert.ok(ui.query("Pre-merge check help"));

    // Toggle Up-to-date base on: autosaves immediately.
    ui.press("Up-to-date base");
    await settle(() => app.calls.length === 1, "toggle saved");
    const baseRow = row("acowtancy", "Acowtancy", [repo("acme/acowtancy-v2")]);
    app.set({
      data: settingsOf([
        {
          ...baseRow,
          project: { ...baseRow.project, requireUpToDateBase: true },
        },
      ]),
    });
    assert.equal(ui.get("Up-to-date base").props.accessibilityState?.checked, true);
    assert.equal(textOf(ui.get("Up-to-date base")), "On");
    assert.deepEqual(app.calls[0], [
      "project.upsert",
      {
        key: "acowtancy",
        name: "Acowtancy",
        repositories: [repo("acme/acowtancy-v2")],
        requireUpToDateBase: true,
      },
    ]);

    // Enter a single-line pre-merge check command: autosaves on blur/debounce.
    ui.type("Pre-merge check", "effigy farmyard/host:check");
    ui.get("Pre-merge check").props.onBlur();
    await settle(() => app.calls.length === 2, "pre-merge check saved");
    app.set({
      data: settingsOf([
        {
          ...baseRow,
          project: {
            ...baseRow.project,
            requireUpToDateBase: true,
            preMergeCheck: "effigy farmyard/host:check",
          },
        },
      ]),
    });
    assert.deepEqual(app.calls[1], [
      "project.upsert",
      {
        key: "acowtancy",
        name: "Acowtancy",
        repositories: [repo("acme/acowtancy-v2")],
        requireUpToDateBase: true,
        preMergeCheck: "effigy farmyard/host:check",
      },
    ]);

    // Multi-line command is held back and not saved.
    ui.type("Pre-merge check", "effigy a\neffigy b");
    ui.get("Pre-merge check").props.onBlur();
    assert.equal(app.calls.length, 2);

    // Clearing the command saves null (removes the command) and toggling off saves false.
    ui.type("Pre-merge check", "");
    ui.get("Pre-merge check").props.onBlur();
    await settle(() => app.calls.length === 3, "pre-merge check cleared");
    app.set({
      data: settingsOf([
        {
          ...baseRow,
          project: { ...baseRow.project, requireUpToDateBase: true },
        },
      ]),
    });
    assert.deepEqual(app.calls[2], [
      "project.upsert",
      {
        key: "acowtancy",
        name: "Acowtancy",
        repositories: [repo("acme/acowtancy-v2")],
        requireUpToDateBase: true,
        preMergeCheck: null,
      },
    ]);

    ui.press("Up-to-date base");
    await settle(() => app.calls.length === 4, "toggle off saved");
    app.set({
      data: settingsOf([baseRow]),
    });
    assert.equal(ui.get("Up-to-date base").props.accessibilityState?.checked, false);
    const toggleCall = required(app.calls[3], "the toggle save");
    assert.equal(toggleCall[1].requireUpToDateBase, false);
  } finally {
    done(ui);
  }
});

test("a project keeps test temp on RAM or the scratch drive and says which it saved", async () => {
  const baseRow = row("acowtancy", "Acowtancy", [repo("acme/acowtancy-v2")]);
  const app = harness(settingsOf([baseRow]));
  const ui = await app.mount(false);
  try {
    ui.press("Acowtancy");
    // RAM is the default, so the placement is shown and nothing is written yet.
    assert.equal(textOf(ui.get("Test temp, RAM")), "RAM");
    assert.equal(ui.get("Test temp, RAM").props.accessibilityRole, "button");
    assert.ok(ui.query("Test temp help"), "the explanation lives in (?)");
    assert.equal(app.calls.length, 0);

    ui.press("Test temp, RAM");
    ui.press("Test temp: Scratch drive");
    await settle(() => app.calls.length === 1, "scratch drive saved");
    assert.deepEqual(app.calls[0], [
      "project.upsert",
      {
        key: "acowtancy",
        name: "Acowtancy",
        repositories: [repo("acme/acowtancy-v2")],
        testTemp: "scratch",
      },
    ]);
    app.set({
      data: settingsOf([{ ...baseRow, project: { ...baseRow.project, testTemp: "scratch" } }]),
    });
    assert.equal(textOf(ui.get("Test temp, Scratch drive")), "Scratch drive");

    // Returning to RAM is sent too, because the stored placement is not the default.
    ui.press("Test temp, Scratch drive");
    ui.press("Test temp: RAM");
    await settle(() => app.calls.length === 2, "ram saved");
    assert.deepEqual(app.calls[1], [
      "project.upsert",
      {
        key: "acowtancy",
        name: "Acowtancy",
        repositories: [repo("acme/acowtancy-v2")],
        testTemp: "ram",
      },
    ]);
  } finally {
    done(ui);
  }
});

test("Settings → Projects drives the Rust adapter for premerge edits, planner clear and repository moves without merge-check", async () => {
  const { createRustAdapter } = await import("../client/web/rust-adapter");
  const { createRustApi } = await import("../client/web/rust-api");
  const contracts = {
    ...(await import("../shared/rpc/project-settings")),
    ...(await import("../shared/rpc/settings")),
    ...(await import("../shared/rpc/projects")),
    ...(await import("../shared/rpc/project-management")),
    ...(await import("../shared/rpc/state")),
    ...(await import("../shared/rpc/work-storage")),
    ...(await import("../shared/rpc/hosts")),
  };
  const requests: Array<{ method: string; path: string }> = [];
  let revision = 1;
  let storedProjects: Record<
    string,
    {
      name: string;
      archived: boolean;
      plannerClaim?: { thread: string; occurrence: string };
      repositories: Array<{ origin: string; path: string; base: string }>;
      requireUpToDateBase?: boolean;
      preMergeCheck?: string;
    }
  > = {
    alpha: {
      name: "Alpha",
      archived: false,
      plannerClaim: { thread: "planner-thread-1", occurrence: "claim-1" },
      repositories: [
        {
          origin: "acme/alpha",
          path: "/workspace/user/Dev/alpha",
          base: "main",
        },
      ],
    },
    beta: {
      name: "Beta",
      archived: false,
      repositories: [
        { origin: "acme/beta", path: "/workspace/user/Dev/beta", base: "main" },
        {
          origin: "acme/beta-docs",
          path: "/workspace/user/Dev/beta-docs",
          base: "trunk",
        },
      ],
    },
    // The Rust engine's implicit project for a first-sighted repository: a
    // `repo-<sha256>` key holding only it, still named after it.
    [`repo-${"0123456789abcdef".repeat(4)}`]: {
      name: "gamma",
      archived: false,
      repositories: [{ origin: "acme/gamma", path: "/workspace/user/Dev/gamma", base: "main" }],
    },
  };

  const alphaProject = () => {
    const project = storedProjects.alpha;
    assert.ok(project, "the stored alpha project");
    return project;
  };
  const projectsPayload = () => ({
    settings: {
      value: { projects: storedProjects },
      revision: String(revision),
      configured: true,
    },
    resolvedPlanners: { alpha: "planner-thread-1", beta: null },
    verifiedPlanners: { alpha: ["planner-thread-1"], beta: [] },
    archives: {},
  });
  const fetcher = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input).replace("/api/engine", "");
    const method = init?.method ?? "GET";
    requests.push({ method, path });
    const json = (body: unknown, status = 200) =>
      new Response(JSON.stringify(body), {
        status,
        headers: { "content-type": "application/json" },
      });
    if (path === "/session") {
      return json({ id: "op", canEditSettings: true, planningProjects: null });
    }
    if (method === "GET" && /^\/settings\/(profiles|dispatch|hosts|storage)$/.test(path)) {
      const domains = {
        profiles: {
          value: { profiles: [] },
          revision: "1",
          configured: true,
          effectiveGroups: {},
        },
        dispatch: {
          value: {
            usage: "normal",
            usageUntilMs: null,
            heavySlots: 1,
            totalSlots: 2,
            projectDefaultSlots: 2,
            projectSlotOverrides: {},
            mode: "running",
          },
          revision: "1",
          configured: true,
        },
        projects: projectsPayload(),
        hosts: {
          settings: { value: { t3: null }, revision: "1", configured: true },
          active: { endpoint: "http://127.0.0.1:3773/", status: "reachable" },
        },
        storage: {
          settings: {
            value: {
              enabled: true,
              workRoot: null,
              scratchRoot: null,
              logRoot: null,
              retention: { keepNewest: 5, maxAgeDays: null },
            },
            revision: "1",
            configured: true,
          },
          active: {
            databaseRoot: "/e/db",
            workRoot: "/e/work",
            backupRoot: "/e/backups",
            scratchRoot: "/e/scratch",
            logRoot: "/e/logs",
          },
        },
      };
      return json(Object.entries(domains).find(([key]) => path === `/settings/${key}`)?.[1]);
    }
    if (path === "/settings/projects" && method === "GET") {
      return json(projectsPayload());
    }
    if (path === "/settings/projects" && method === "PUT") {
      const body = JSON.parse(String(init?.body)) as {
        revision: string;
        value: { projects: typeof storedProjects };
      };
      assert.equal(body.revision, String(revision));
      storedProjects = body.value.projects;
      revision++;
      return json(projectsPayload());
    }
    if (path === "/settings/projects/alpha/clear-planner" && method === "POST") {
      delete alphaProject().plannerClaim;
      revision++;
      return json(projectsPayload());
    }
    if (path === "/settings/projects/reassign" && method === "POST") {
      const body = JSON.parse(String(init?.body)) as {
        revision: string;
        origin: string;
        toProject: string;
      };
      assert.equal(body.revision, String(revision));
      const from = Object.values(storedProjects).find((entry) =>
        entry.repositories.some((candidate) => candidate.origin === body.origin),
      )!;
      const movedRepo = from.repositories.find((candidate) => candidate.origin === body.origin)!;
      from.repositories = from.repositories.filter((candidate) => candidate.origin !== body.origin);
      const destination = storedProjects[body.toProject];
      assert.ok(destination);
      destination.repositories.push(movedRepo);
      revision++;
      return json(projectsPayload());
    }
    return json({ error: `unexpected ${method} ${path}` }, 404);
  }) as typeof fetch;

  const adapter = createRustAdapter(createRustApi(fetcher));
  const rpcCalls: string[] = [];
  const invoke = async (method: string, input: unknown) => {
    rpcCalls.push(method);
    if (method === "backup.list") return { snapshots: [], localError: null };
    switch (method) {
      case contracts.uiSnapshot.name:
        return adapter.rpc(contracts.uiSnapshot, contracts.uiSnapshot.input.parse(input));
      case contracts.capacityState.name:
        return adapter.rpc(contracts.capacityState, contracts.capacityState.input.parse(input));
      case contracts.configureCapacity.name:
        return adapter.rpc(
          contracts.configureCapacity,
          contracts.configureCapacity.input.parse(input),
        );
      case contracts.configureProjectDispatchLimit.name:
        return adapter.rpc(
          contracts.configureProjectDispatchLimit,
          contracts.configureProjectDispatchLimit.input.parse(input),
        );
      case contracts.configureUsage.name:
        return adapter.rpc(contracts.configureUsage, contracts.configureUsage.input.parse(input));
      case contracts.queueControl.name:
        return adapter.rpc(contracts.queueControl, contracts.queueControl.input.parse(input));
      case contracts.stopThreads.name:
        return adapter.rpc(contracts.stopThreads, contracts.stopThreads.input.parse(input));
      case contracts.configureProfile.name:
        return adapter.rpc(
          contracts.configureProfile,
          contracts.configureProfile.input.parse(input),
        );
      case contracts.configurePool.name:
        return adapter.rpc(contracts.configurePool, contracts.configurePool.input.parse(input));
      case contracts.availabilityControl.name:
        return adapter.rpc(
          contracts.availabilityControl,
          contracts.availabilityControl.input.parse(input),
        );
      case contracts.createNucleusProfile.name:
        return adapter.rpc(
          contracts.createNucleusProfile,
          contracts.createNucleusProfile.input.parse(input),
        );
      case contracts.updateNucleusProfile.name:
        return adapter.rpc(
          contracts.updateNucleusProfile,
          contracts.updateNucleusProfile.input.parse(input),
        );
      case contracts.removeNucleusProfile.name:
        return adapter.rpc(
          contracts.removeNucleusProfile,
          contracts.removeNucleusProfile.input.parse(input),
        );
      case contracts.listNucleusProfiles.name:
        return adapter.rpc(
          contracts.listNucleusProfiles,
          contracts.listNucleusProfiles.input.parse(input),
        );
      case contracts.readProfileVocabulary.name:
        return adapter.rpc(
          contracts.readProfileVocabulary,
          contracts.readProfileVocabulary.input.parse(input),
        );
      case contracts.readProfileCompatibility.name:
        return adapter.rpc(
          contracts.readProfileCompatibility,
          contracts.readProfileCompatibility.input.parse(input),
        );
      case contracts.hostList.name:
        return adapter.rpc(contracts.hostList, contracts.hostList.input.parse(input));
      case contracts.hostRemove.name:
        return adapter.rpc(contracts.hostRemove, contracts.hostRemove.input.parse(input));
      case contracts.projectSettings.name:
        return adapter.rpc(contracts.projectSettings, contracts.projectSettings.input.parse(input));
      case contracts.projects.name:
        return adapter.rpc(contracts.projects, contracts.projects.input.parse(input));
      case contracts.projectGet.name:
        return adapter.rpc(contracts.projectGet, contracts.projectGet.input.parse(input));
      case contracts.projectUpsert.name:
        return adapter.rpc(contracts.projectUpsert, contracts.projectUpsert.input.parse(input));
      case contracts.projectSetPlanner.name:
        return adapter.rpc(
          contracts.projectSetPlanner,
          contracts.projectSetPlanner.input.parse(input),
        );
      case contracts.projectManagementPreview.name:
        return adapter.rpc(
          contracts.projectManagementPreview,
          contracts.projectManagementPreview.input.parse(input),
        );
      case contracts.projectManage.name:
        return adapter.rpc(contracts.projectManage, contracts.projectManage.input.parse(input));
      case contracts.projectMerge.name:
        return adapter.rpc(contracts.projectMerge, contracts.projectMerge.input.parse(input));
      case contracts.workStorage.name:
        return adapter.rpc(contracts.workStorage, contracts.workStorage.input.parse(input));
      case contracts.saveWorkStorage.name:
        return adapter.rpc(contracts.saveWorkStorage, contracts.saveWorkStorage.input.parse(input));
      default:
        throw new Error(`Unknown RPC ${method}`);
    }
  };

  const { QueueSettingsScreen } = await import("../client/settings-screen");
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h((props) => props.children, {
        children: h(PluginRpcProvider, {
          invoke: invoke as never,
          children: h(QueueSettingsScreen as never, {
            theme: { colors: dark },
            layout: { compact: false, platform: "ios" },
            host: { id: "t3code:synthetic", label: "T3" },
          }),
        }),
      }),
    }),
  );
  try {
    ui.get("Nucleus settings").props.onLayout({
      nativeEvent: { layout: { width: 1024 } },
    });
    await settle(() => ui.text().includes("Usage level"), "limits");
    ui.press("Projects");
    await settle(() => Boolean(ui.query("Alpha")), "projects list");
    ui.press("Alpha");
    await settle(() => Boolean(ui.query("Project name")), "opened project");
    assert.equal(textOf(ui.get("Base branch for acme/alpha")), "main");
    ui.press("Back to Projects");
    await settle(() => Boolean(ui.query("Beta")), "projects list after Alpha");
    ui.press("Beta");
    await settle(() => Boolean(ui.query("acme/beta-docs")), "opened Beta");
    ui.press("acme/beta-docs");
    await settle(
      () => Boolean(ui.query("Base branch for acme/beta-docs")),
      "Beta docs base branch",
    );
    assert.equal(textOf(ui.get("Base branch for acme/beta-docs")), "trunk");
    ui.press("Back to Projects");
    await settle(() => Boolean(ui.query("Alpha")), "projects list before returning to Alpha");
    ui.press("Alpha");
    await settle(() => Boolean(ui.query("Project name")), "reopened Alpha");

    // Premerge configuration saves and reads back from the adapter.
    ui.press("Up-to-date base");
    await settle(() => alphaProject().requireUpToDateBase === true, "up-to-date base persisted");
    ui.type("Pre-merge check", "effigy engine:check");
    ui.get("Pre-merge check").props.onBlur();
    await settle(
      () => alphaProject().preMergeCheck === "effigy engine:check",
      "pre-merge check persisted",
    );

    // Clear claimed planner works and stays unclaimed after refresh.
    ui.press("Clear claimed planner");
    await settle(() => ui.text().includes("Unclaimed"), "planner cleared");

    // Add repository offers only repositories the engine already knows, each
    // as a move. Gamma still sits in its implicit project; moving it into
    // Alpha lands through the adapter's reassign, never by upserting an
    // unregistered repository the adapter would refuse.
    const upsertsBefore = rpcCalls.filter((method) => method === "project.upsert").length;
    ui.press("Add repository, +");
    assert.equal(
      ui.query("Add repository: Other…"),
      undefined,
      "no unregistered choice is offered",
    );
    ui.press("Add repository: acme/gamma");
    await settle(() => Boolean(ui.query("Move acme/gamma into Alpha")), "gamma move confirm shown");
    ui.press("Move acme/gamma into Alpha");
    await settle(
      () =>
        alphaProject().repositories.some((candidate) => candidate.origin === "acme/gamma") &&
        Boolean(ui.query("acme/gamma")),
      "gamma moved into Alpha through the Rust adapter",
    );
    assert.equal(
      rpcCalls.filter((method) => method === "project.upsert").length,
      upsertsBefore,
      "the move added no repository by upsert",
    );
    assert.ok(
      requests.some((req) => req.method === "POST" && req.path === "/settings/projects/reassign"),
      "the move reassigned on the wire",
    );

    // Moving a repository from Beta reassigns directly without project.merge-check.
    ui.press("Add repository, +");
    ui.press("Add repository: acme/beta-docs · Beta");
    await settle(() => Boolean(ui.query("Move acme/beta-docs into Alpha")), "move confirm shown");
    ui.press("Move acme/beta-docs into Alpha");
    await settle(
      () =>
        alphaProject().repositories.some((candidate) => candidate.origin === "acme/beta-docs") &&
        Boolean(ui.query("acme/beta-docs")),
      "repository moved",
    );
    assert.equal(rpcCalls.includes("project.merge-check"), false);
    assert.equal(rpcCalls.includes("repository.set"), false);

    // Read back the saved premerge settings through project.settings.
    const reread = await adapter.rpc(contracts.projectSettings, {
      project: "alpha",
    });
    assert.equal(reread.projects[0]?.project.requireUpToDateBase, true);
    assert.equal(reread.projects[0]?.project.preMergeCheck, "effigy engine:check");
    assert.equal(
      requests.some((req) => req.path.includes("merge-check")),
      false,
    );
  } finally {
    done(ui);
    client.clear();
  }
});
