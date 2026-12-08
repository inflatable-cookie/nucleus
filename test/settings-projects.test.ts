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
import { type ProjectSettings, type ProjectSettingsRow } from "../shared/schema/project-settings";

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
const tick = () => new Promise((resolve) => setImmediate(resolve));
async function settle(probe: () => boolean, label = "screen") {
  for (const deadline = Date.now() + 3_000; Date.now() < deadline;) {
    if (probe()) return;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  assert.fail(`${label} did not settle`);
}
const contains = (node: HostNode | string, label: string): boolean =>
  typeof node !== "string" &&
  (node.props.accessibilityLabel === label ||
    node.children.some((child) => contains(child, label)));
const textOf = (node: HostNode | string): string =>
  typeof node === "string" ? node : node.children.map(textOf).join("");

const repo = (origin: string, path = `/workspace/user/Dev/${origin.split("/")[1]}`) => ({
  origin,
  path,
});
function row(
  key: string,
  name: string,
  repos: Array<{ origin: string | null; path: string }>,
  extra: Partial<ProjectSettingsRow> = {},
): ProjectSettingsRow {
  return {
    project: {
      key,
      name,
      version: 1,
      repositories: repos,
      primary: required(repos[0], "the first repository"),
      drain: null,
    },
    repositories: repos.map((repository, index) => ({
      repository,
      primary: index === 0,
      settings: null,
    })),
    slots: { value: 4, override: null },
    plannerLive: null,
    plannerTicket: null,
    problems: [],
    ...extra,
  };
}
const implicit = (origin: string, extra: Partial<ProjectSettingsRow> = {}) =>
  row(
    `repo-${Buffer.from(origin).toString("hex").padEnd(20, "0").slice(0, 20)}`,
    origin.split("/").at(1) ?? origin,
    [repo(origin)],
    extra,
  );
const settingsOf = (projects: ProjectSettingsRow[]): ProjectSettings => ({
  defaultSlots: 4,
  projects,
});

const board = {
  revision: 1,
  connected: true,
  hostId: "host",
  paused: false,
  error: "",
  quiet: true,
  activeWorkers: 0,
  unsettled: 0,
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
  projectCapacities: [],
  prStates: {},
  usage: { level: "normal", setLevel: "normal", until: null, expired: false },
  backup: { newestSnapshotAt: new Date().toISOString(), localError: null },
};

async function screen(width: number, invoke: (method: string, input: unknown) => Promise<unknown>) {
  const { QueueSettingsScreen } = await import("../client/settings-screen");
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: invoke as never,
        children: h(QueueSettingsScreen as never, {
          theme: { colors: dark },
          layout: { compact: false, platform: "ios" },
          host: { id: "host", label: "Host" },
        }),
      }),
    }),
  );
  ui.get("Nucleus settings").props.onLayout({ nativeEvent: { layout: { width } } });
  return ui;
}
function openProjects(ui: Awaited<ReturnType<typeof screen>>, width: number) {
  void width;
  ui.press("Projects");
}
const done = (ui: { update(next: React.ReactElement): void }) => ui.update(h("View"));

test("helpers: sorted by name, filter by name or repository, implicit repositories, derived keys and host paths", async () => {
  const {
    sortProjectRows,
    filterProjectRows,
    implicitRepositories,
    projectKeyFor,
    withoutHostPaths,
  } = await import("../client/projects-settings");
  const rows = [
    implicit("acme/zeta"),
    row("consumer-app", "Consumer-App", [repo("acme/sound")]),
    implicit("acme/alpha"),
    row("project-c", "Project-C", [repo("acme/project-c"), repo("acme/project-f")]),
  ];
  assert.deepEqual(
    sortProjectRows(rows).map((entry) => entry.project.name),
    ["alpha", "Consumer-App", "Project-C", "zeta"],
  );
  assert.deepEqual(
    filterProjectRows(rows, "PROJECT-F").map((entry) => entry.project.name),
    ["Project-C"],
    "a repository name matches too",
  );
  assert.deepEqual(filterProjectRows(rows, "  ").length, 4);
  const renamed = implicit("acme/renamed");
  renamed.project.name = "Renamed by operator";
  assert.deepEqual(
    implicitRepositories([...rows, renamed]).map((entry) => entry.origin),
    ["acme/alpha", "acme/zeta"],
    "only implicit projects still named after their repository; named and renamed projects are not offered",
  );
  assert.equal(projectKeyFor("Nucleus UI", []), "nucleus-ui");
  assert.equal(
    projectKeyFor("Nucleus", ["nucleus", "nucleus-2"]),
    "nucleus-3",
    "a numeric suffix on collision",
  );
  assert.equal(projectKeyFor("2026 plans", []), "project-2026-plans", "a key starts with a letter");
  assert.equal(projectKeyFor("✨", []), "project");
  assert.equal(projectKeyFor("Café Ünïcode", []), "cafe-unicode");
  assert.match(projectKeyFor("x".repeat(300), []), /^x{1,60}$/);
  assert.equal(
    withoutHostPaths(`Repository ${syntheticHome}/Dev/book already belongs to project book`),
    "Repository book already belongs to project book",
  );
  assert.equal(
    withoutHostPaths("acme/app already belongs to project project-c"),
    "acme/app already belongs to project project-c",
    "an owner/name is not a path",
  );
});

test("wide and narrow: one-line rows sorted by name, one problem icon with its tooltip in the overlay layer", async () => {
  const long =
    "A project name long enough to run past the settings column on a phone and keep going";
  const data = settingsOf([
    implicit("acme/book"),
    row("nucleus", "Nucleus", [repo("acme/nucleus")], {
      problems: ["Planner thread is gone", "Planner ticket pending"],
    }),
    row("consumer-app", "Consumer-App", [repo("acme/sound")], { problems: ["No planner"] }),
    row("long", long, [repo("acme/long")]),
  ]);
  for (const width of [1024, 390]) {
    const ui = await screen(width, async (method) =>
      method === "queue.ui-snapshot"
        ? board
        : method === "project.settings"
          ? data
          : method === "backup.list"
            ? { snapshots: [], localError: null }
            : {},
    );
    await settle(() => ui.text().includes("Usage level"), "limits");
    openProjects(ui, width);
    await settle(() => ui.text().includes("Consumer-App"), "projects");
    const labels = ui
      .all(/^(book|Nucleus|Consumer-App|A project name[^,]*)(,|$)/)
      .map((node) => node.props.accessibilityLabel);
    assert.deepEqual(
      labels,
      [
        `${long}`,
        "book",
        "Consumer-App, No planner",
        "Nucleus, Planner thread is gone, Planner ticket pending",
      ],
      `${width}: sorted by name, problems in the row label`,
    );
    const longName = ui.ofType("Text").find((node) => textOf(node) === long)!;
    assert.equal(longName.props.numberOfLines, 1, `${width}: a long name stays on one line`);
    assert.doesNotMatch(
      ui.text(),
      /repo-|\/workspace\/user|acme\//,
      `${width}: no keys, paths or origins on the rows`,
    );
    assert.equal(ui.all("Nucleus problems").length, 1, `${width}: one icon however many problems`);
    assert.equal(ui.query("book problems"), undefined, `${width}: no icon without a problem`);
    assert.equal(ui.query("Filter projects"), undefined, `${width}: no filter at 4 rows`);
    const layer = () =>
      ui.ofType("View").find((node) => node.props.testID === "nucleus-popover-layer")!;
    ui.press("Nucleus problems");
    assert.ok(
      contains(layer(), "Nucleus problems help text"),
      `${width}: the tooltip renders in the overlay layer`,
    );
    assert.match(
      textOf(layer()),
      /Planner thread is gone\nPlanner ticket pending/,
      `${width}: worst first, one per line`,
    );
    ui.get("Nucleus problems").props.onBlur();
    assert.equal(ui.query("Nucleus problems help text"), undefined);
    ui.get("Nucleus problems").props.onHoverIn();
    assert.ok(ui.query("Nucleus problems help text"), `${width}: hover opens it too`);
    done(ui);
  }
});

test("the filter appears above 12 rows and matches names", async () => {
  const many = Array.from({ length: 13 }, (_, index) =>
    implicit(`acme/repo${String(index).padStart(2, "0")}`),
  );
  const { ProjectsSection } = await import("../client/projects-settings");
  const { PopoverHost } = await import("../client/popover");
  const render = (projects: ProjectSettingsRow[]) =>
    h(
      QueryClientProvider,
      { client: new QueryClient({ defaultOptions: { queries: { retry: false } } }) },
      h(PluginRpcProvider, {
        invoke: async () => assert.fail("no RPC here"),
        children: h(
          PopoverHost,
          null,
          h(ProjectsSection, {
            c: dark,
            compact: false,
            inset: 24,
            query: { data: settingsOf(projects), error: null, isPending: false, refetch: () => {} },
          }),
        ),
      }),
    );
  const twelve = mount(render(many.slice(0, 12)));
  assert.equal(twelve.query("Filter projects"), undefined, "12 rows: no filter");
  done(twelve);
  const ui = mount(render(many));
  assert.equal(ui.get("Filter projects").props.placeholder, "Filter");
  ui.type("Filter projects", "repo07");
  assert.deepEqual(
    ui.all(/^repo07$/).map((node) => node.props.accessibilityLabel),
    ["repo07"],
  );
  ui.type("Filter projects", "nothing like it");
  assert.match(ui.text(), /No projects match/);
  done(ui);
});

test("loading, empty, failure with Retry, and a stale list that keeps its rows", async () => {
  const { ProjectsSection } = await import("../client/projects-settings");
  const { PopoverHost } = await import("../client/popover");
  let retried = 0;
  const render = (query: {
    data: ProjectSettings | undefined;
    error: unknown;
    isPending: boolean;
  }) =>
    h(
      QueryClientProvider,
      { client: new QueryClient({ defaultOptions: { queries: { retry: false } } }) },
      h(PluginRpcProvider, {
        invoke: async () => assert.fail("no RPC here"),
        children: h(
          PopoverHost,
          null,
          h(ProjectsSection, {
            c: dark,
            compact: true,
            inset: 16,
            query: {
              ...query,
              refetch: () => {
                retried++;
              },
            },
          }),
        ),
      }),
    );
  const ui = mount(render({ data: undefined, error: null, isPending: true }));
  assert.match(ui.text(), /Loading projects…/);
  ui.update(render({ data: settingsOf([]), error: null, isPending: false }));
  assert.match(ui.text(), /No projects/);
  ui.update(
    render({
      data: undefined,
      error: new Error(`socket closed at ${syntheticHome}/.local/share/nucleus/run.sock`),
      isPending: false,
    }),
  );
  assert.match(ui.text(), /Couldn't load projects/);
  assert.equal(ui.text().includes(syntheticHome), false, "host paths are removed from the reason");
  ui.press("Retry projects");
  assert.equal(retried, 1);
  ui.update(
    render({
      data: settingsOf([implicit("acme/book")]),
      error: new Error("offline"),
      isPending: false,
    }),
  );
  assert.ok(ui.get("book"), "a stale list keeps its rows");
  assert.ok(ui.get("Projects problems"), "with a warning icon on the header");
  assert.doesNotMatch(ui.text(), /Couldn't load projects/);
  done(ui);
});

test("a refused archive or restore names its engine error on the project row, and the same button retries it", async () => {
  const { createRustAdapter } = await import("../client/web/rust-adapter");
  const { createRustApi } = await import("../client/web/rust-api");
  const { rustProjectArchive } = await import("../client/rust-contracts");
  // The engine's wire shapes: a settings read is `{settings:{value,revision,configured}, resolvedPlanners}`,
  // and a refused write is `{error: "<message>"}` with its status (settings.rs, web.rs `ApiError`).
  const refusals: Array<{ status: number; error: string }> = [];
  const writes: boolean[] = [];
  let revision = 1;
  let archived = false;
  const view = () => ({
    settings: {
      value: {
        projects: {
          nucleus: {
            name: "Nucleus",
            archived,
            repositories: [
              { origin: "acme/nucleus", path: "/workspace/user/Dev/nucleus", base: "main" },
            ],
          },
        },
      },
      revision: String(revision),
      configured: true,
    },
    resolvedPlanners: {},
  });
  const fetcher = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input).replace("/api/engine", "");
    const json = (body: unknown, status = 200) =>
      new Response(JSON.stringify(body), {
        status,
        headers: { "content-type": "application/json" },
      });
    if (path === "/settings/projects" && init?.method === "PUT") {
      const refusal = refusals.shift();
      if (refusal) return json({ error: refusal.error }, refusal.status);
      const value = (
        JSON.parse(String(init.body)) as { value: { projects: { nucleus: { archived: boolean } } } }
      ).value;
      writes.push(value.projects.nucleus.archived);
      archived = value.projects.nucleus.archived;
      revision++;
      return json(view());
    }
    if (path === "/settings/projects") return json(view());
    return json({ error: `no route ${path}` }, 404);
  }) as typeof fetch;
  const adapter = createRustAdapter(createRustApi(fetcher));
  // While set, the project list read waits here, so a test can observe the control before the refresh lands.
  let holdRefresh: Promise<void> | null = null;
  const invoke = async (method: string, input: unknown) => {
    if (method === "queue.ui-snapshot") return board;
    if (method === "project.settings") {
      await holdRefresh;
      return settingsOf([row("nucleus", "Nucleus", [repo("acme/nucleus")], { archived })]);
    }
    if (method === "backup.list") return { snapshots: [], localError: null };
    if (method === "rust.project.archive") return adapter.rpc(rustProjectArchive, input as never);
    return {};
  };
  const ui = await screen(1024, invoke);
  await settle(() => ui.text().includes("Usage level"), "limits");
  openProjects(ui, 1024);
  await settle(() => Boolean(ui.query("Archive Nucleus")), "archive button");

  // The row's alert is text the screen reader reads: the operation and the engine's own message, with no label overriding them.
  const alerts = () =>
    ui
      .ofType("Text")
      .filter((node) => node.props.accessibilityRole === "alert")
      .map(textOf);

  refusals.push({ status: 409, error: "the settings changed. Read them again before saving." });
  ui.press("Archive Nucleus");
  await settle(
    () =>
      ui
        .text()
        .includes("Couldn't archive Nucleus: the settings changed. Read them again before saving."),
    "refused archive",
  );
  assert.deepEqual(
    alerts(),
    ["Couldn't archive Nucleus: the settings changed. Read them again before saving."],
    "the refusal is the row alert",
  );
  assert.equal(
    ui.get("Archive Nucleus").props.disabled,
    false,
    "the control is enabled again after a refusal",
  );
  assert.deepEqual(writes, [], "nothing was written");

  ui.press("Archive Nucleus");
  await settle(
    () => Boolean(ui.query("Restore Nucleus")) && !ui.text().includes("Couldn't archive"),
    "archive retry",
  );
  assert.deepEqual(writes, [true], "the retry archived the project");
  assert.deepEqual(alerts(), [], "a new attempt clears the old refusal");

  refusals.push({ status: 400, error: "Nucleus discovers project routes from T3" });
  ui.press("Restore Nucleus");
  await settle(() => alerts().length === 1, "refused restore");
  assert.deepEqual(
    alerts(),
    ["Couldn't restore Nucleus: Nucleus discovers project routes from T3"],
    "a refused restore names restore, not archive",
  );
  assert.equal(
    ui.get("Restore Nucleus").props.disabled,
    false,
    "restore is enabled again after a refusal",
  );
  assert.equal(archived, true, "the refused restore left the project archived");

  // A successful restore keeps the control busy until the list has been read again.
  let releaseRefresh!: () => void;
  holdRefresh = new Promise<void>((resolve) => {
    releaseRefresh = resolve;
  });
  ui.press("Restore Nucleus");
  await settle(() => writes.length === 2, "restore write");
  assert.deepEqual(alerts(), [], "a new attempt clears the restore refusal");
  await settle(
    () => ui.get("Restore Nucleus").props.disabled === true,
    "control busy while the list is read",
  );
  releaseRefresh();
  holdRefresh = null;
  await settle(
    () =>
      Boolean(ui.query("Archive Nucleus")) && ui.get("Archive Nucleus").props.disabled === false,
    "refresh settles",
  );
  assert.deepEqual(writes, [true, false], "the restore wrote once and the list shows Archive");
  done(ui);
});

test("archived project rows show current actor, reason and time, or unavailable evidence without resurfacing an earlier archive", async () => {
  const { createRustAdapter } = await import("../client/web/rust-adapter");
  const { createRustApi } = await import("../client/web/rust-api");
  const { rustProjectArchive } = await import("../client/rust-contracts");
  const { formatLocalDateTime } = await import("../shared/date-time");
  const firstAt = 1_796_173_500_000;
  let revision = 1;
  let archived = false;
  let failAuditCommit = false;
  const archives: Record<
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
  const view = () => ({
    settings: {
      value: {
        projects: {
          nucleus: {
            name: "Nucleus",
            archived,
            repositories: [
              { origin: "acme/nucleus", path: "/workspace/user/Dev/nucleus", base: "main" },
            ],
          },
          legacy: {
            name: "Legacy",
            archived: true,
            repositories: [
              { origin: "acme/legacy", path: "/workspace/user/Dev/legacy", base: "main" },
            ],
          },
        },
      },
      revision: String(revision),
      configured: true,
    },
    resolvedPlanners: {},
    archives,
  });
  archives.legacy = {
    project: "legacy",
    action: "archive",
    actor: "operator-cli",
    reason: "Superseded by v2",
    atMs: firstAt - 86_400_000,
  };
  const fetcher = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input).replace("/api/engine", "");
    const json = (body: unknown, status = 200) =>
      new Response(JSON.stringify(body), {
        status,
        headers: { "content-type": "application/json" },
      });
    if (path === "/settings/projects" && init?.method === "PUT") {
      const value = (
        JSON.parse(String(init.body)) as { value: { projects: { nucleus: { archived: boolean } } } }
      ).value;
      archived = value.projects.nucleus.archived;
      revision++;
      if (!archived) {
        delete archives.nucleus;
      } else if (failAuditCommit) {
        delete archives.nucleus;
        return json({ error: "database commit failed after registry publication" }, 503);
      } else {
        archives.nucleus = {
          project: "nucleus",
          action: "archive",
          actor: "alpha-planner",
          actorLabel: "Alpha planner",
          reason: "First archive reason",
          atMs: firstAt,
        };
      }
      return json(view());
    }
    if (path === "/settings/projects") return json(view());
    if (/^\/settings\/(profiles|dispatch|hosts|storage)$/.test(path)) {
      const domains = {
        profiles: { value: { profiles: [] }, revision: "1", configured: true, effectiveGroups: {} },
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
        projects: view(),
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
    if (path === "/session")
      return json({ id: "op", canEditSettings: true, planningProjects: null });
    return json({ error: `no route ${path}` }, 404);
  }) as typeof fetch;

  const adapter = createRustAdapter(createRustApi(fetcher));
  const { projectSettings } = await import("../shared/rpc/project-settings");
  const invoke = async (method: string, input: unknown) => {
    if (method === "queue.ui-snapshot") return board;
    if (method === "project.settings") return adapter.rpc(projectSettings, input as never);
    if (method === "backup.list") return { snapshots: [], localError: null };
    if (method === "rust.project.archive") return adapter.rpc(rustProjectArchive, input as never);
    return {};
  };

  const ui = await screen(1024, invoke);
  await settle(() => ui.text().includes("Usage level"), "limits");
  openProjects(ui, 1024);
  await settle(() => Boolean(ui.query("Archive Nucleus")), "projects");

  const alerts = () =>
    ui
      .ofType("Text")
      .filter((node) => node.props.accessibilityRole === "alert")
      .map(textOf);

  // Legacy row without actorLabel displays the raw actor, formatted time, and reason.
  assert.ok(
    ui
      .text()
      .includes(
        `Archived ${formatLocalDateTime(new Date(firstAt - 86_400_000).toISOString())} by operator-cli`,
      ),
  );
  assert.ok(ui.text().includes("Superseded by v2"));

  // 1. Archive Nucleus cleanly: displays actorLabel, formatted time, and reason; raw actor opens in tooltip.
  ui.press("Archive Nucleus");
  await settle(
    () => Boolean(ui.query("Restore Nucleus")) && ui.text().includes("First archive reason"),
    "first archive",
  );
  assert.ok(
    ui
      .text()
      .includes(
        `Archived ${formatLocalDateTime(new Date(firstAt).toISOString())} by Alpha planner`,
      ),
  );
  assert.doesNotMatch(ui.text(), /alpha-planner/);
  ui.get("Alpha planner (alpha-planner)").props.onHoverIn();
  assert.ok(ui.text().includes("alpha-planner"), "hovering actor shows raw actor ID");
  ui.get("Alpha planner (alpha-planner)").props.onHoverOut();
  assert.deepEqual(alerts(), []);

  // 2. Restore Nucleus cleanly: archive audit disappears.
  ui.press("Restore Nucleus");
  await settle(
    () => Boolean(ui.query("Archive Nucleus")) && !ui.text().includes("First archive reason"),
    "restore",
  );
  assert.deepEqual(alerts(), []);

  // 3. Re-archive with audit commit failure: project is archived, earlier archive is NOT shown, unavailable notice appears.
  failAuditCommit = true;
  ui.press("Archive Nucleus");
  await settle(
    () => Boolean(ui.query("Restore Nucleus")) && ui.text().includes("Archived · no audit record"),
    "failed commit archive",
  );
  assert.doesNotMatch(
    ui.text(),
    /First archive reason/,
    "earlier archive must not appear as current",
  );
  assert.ok(ui.text().includes("Archived · no audit record"));
  assert.ok(ui.query("Archive audit help"), "missing audit details have an accessible help button");
  ui.press("Archive audit help");
  assert.match(ui.text(), /The actor, reason, and time of this archive could not be verified\./);
  assert.ok(ui.query("Archive audit help text"), "the help button opens its explanation");
  assert.equal(alerts().length, 1, "only the write refusal uses alert role");
  assert.match(required(alerts()[0], "the archive alert"), /Couldn't archive Nucleus/);

  // 4. Subsequent clean restore works and clears the unavailable audit notice.
  failAuditCommit = false;
  ui.press("Restore Nucleus");
  await settle(
    () =>
      Boolean(ui.query("Archive Nucleus")) &&
      !ui.text().includes("Current archive audit unavailable"),
    "restore after commit failure",
  );
  assert.deepEqual(alerts(), []);
  done(ui);
});

test("pre-binding archived project shows unavailable audit state in mounted Settings -> Projects", async () => {
  const { createRustAdapter } = await import("../client/web/rust-adapter");
  const { createRustApi } = await import("../client/web/rust-api");
  const { projectSettings } = await import("../shared/rpc/project-settings");
  const view = () => ({
    settings: {
      value: {
        projects: {
          legacy: {
            name: "Legacy",
            archived: true,
            repositories: [
              { origin: "acme/legacy", path: "/workspace/user/Dev/legacy", base: "main" },
            ],
          },
        },
      },
      revision: "1",
      configured: true,
    },
    resolvedPlanners: {},
    archives: {},
  });
  const fetcher = (async (input: RequestInfo | URL) => {
    const path = String(input).replace("/api/engine", "");
    const json = (body: unknown, status = 200) =>
      new Response(JSON.stringify(body), {
        status,
        headers: { "content-type": "application/json" },
      });
    if (path === "/settings/projects") return json(view());
    if (/^\/settings\/(profiles|dispatch|hosts|storage)$/.test(path)) {
      const domains = {
        profiles: { value: { profiles: [] }, revision: "1", configured: true, effectiveGroups: {} },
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
        projects: view(),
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
    if (path === "/session")
      return json({ id: "op", canEditSettings: true, planningProjects: null });
    return json({ error: `no route ${path}` }, 404);
  }) as typeof fetch;

  const adapter = createRustAdapter(createRustApi(fetcher));
  const invoke = async (method: string, input: unknown) => {
    if (method === "queue.ui-snapshot") return board;
    if (method === "project.settings") return adapter.rpc(projectSettings, input as never);
    if (method === "backup.list") return { snapshots: [], localError: null };
    return {};
  };

  const ui = await screen(1024, invoke);
  await settle(() => ui.text().includes("Usage level"), "limits");
  openProjects(ui, 1024);
  await settle(
    () => Boolean(ui.query("Restore Legacy")) && ui.text().includes("Archived · no audit record"),
    "pre-binding archived project",
  );
  ui.press("Archive audit help");
  assert.ok(
    ui.query("Archive audit help text"),
    "the pre-binding archive has the same help popover",
  );
  assert.match(ui.text(), /The actor, reason, and time of this archive could not be verified\./);
  assert.deepEqual(
    ui
      .ofType("Text")
      .filter((node) => node.props.accessibilityRole === "alert")
      .map(textOf),
    [],
  );
  done(ui);
});
