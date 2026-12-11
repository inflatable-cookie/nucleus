import { tick, boardDarkFull } from "./support/fixtures";
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { z } from "zod";
import { mount, required, installNativeStubs } from "./support/render";
import {
  workStorageStateSchema,
  type WorkStorageInput,
  type WorkStorageState,
} from "../shared/schema/work-storage";

installNativeStubs();
const h = React.createElement;
// The dark theme roles the Settings screen paints with (Settings is dark-only for now).
const dark = boardDarkFull as never;
const ROOT = "/workspace/volume";
const DEFAULTS = {
  scratchRoot: `${ROOT}/scratch/nucleus`,
  logRoot: `${ROOT}/logs/nucleus`,
  buildsRoot: `${ROOT}/builds/nucleus`,
};
const state = (overrides: Partial<WorkStorageState["overrides"]> = {}): WorkStorageState => ({
  workRoot: ROOT,
  ...DEFAULTS,
  overrides: {
    workRoot: null,
    scratchRoot: null,
    logRoot: null,
    buildsRoot: null,
    ...overrides,
  },
  appliesOnRestart: true,
});

async function panel(props: Record<string, unknown>) {
  const { StoragePanel } = await import("../client/storage-settings");
  const base = {
    c: dark,
    state: state(),
    loading: false,
    loadError: null,
    inset: 16,
    save: async (input: WorkStorageInput) => state({ ...input }),
  };
  const ui = mount(h(StoragePanel as never, { ...base, ...props }));
  return ui;
}
const textOf = (node: { children: Array<unknown> } | string): string =>
  typeof node === "string" ? node : node.children.map((child) => textOf(child as never)).join("");
const jsonResponse = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });

void test("Storage is its own page with one noun per path, the path in force, and the restart note", async () => {
  const ui = await panel({});
  assert.match(ui.text(), /Storage/);
  assert.match(textOf(ui.get("Storage")), /Storage/);
  assert.match(ui.text(), /Changes apply when the Nucleus service next starts\./);
  // The work root and each class are single controls, named by their noun, and
  // each shows the value `settings.json` holds (nothing yet), not the resolved path.
  assert.equal(ui.get("Work root").props.value, "");
  assert.equal(ui.get("Work root").props.placeholder, ROOT);
  assert.match(ui.text(), new RegExp(`in force now: ${ROOT}`));
  for (const [noun, path] of [
    ["Run scratch", DEFAULTS.scratchRoot],
    ["Logs", DEFAULTS.logRoot],
    ["Build output", DEFAULTS.buildsRoot],
  ] as const) {
    const field = ui.get(noun);
    assert.equal(field.props.value, "", `${noun} has no override yet`);
    assert.equal(field.props.placeholder, path, `${noun} shows the path in force`);
    assert.match(
      ui.text(),
      new RegExp(`In force: ${path.replaceAll(/[.*+?^${}()|[\]\\]/g, String.raw`\$&`)}`),
    );
  }
  // Without a Rust home the page edits the work root; the Rust-state proof is the adapter test below.
  assert.deepEqual(
    ui
      .ofType("TextInput")
      .map((node) => String(node.props.accessibilityLabel))
      .sort((a, b) => a.localeCompare(b)),
    ["Build output", "Logs", "Run scratch", "Work root"],
  );
  ui.update(h("View"));
});

void test("saving sends the edited paths, leaves an untouched work root alone, and says when it applies", async () => {
  const calls: WorkStorageInput[] = [];
  const ui = await panel({
    save: async (input: WorkStorageInput) => {
      calls.push(input);
      return state({ scratchRoot: input.scratchRoot ?? null });
    },
  });
  ui.type("Run scratch", `${ROOT}/custom/runs`);
  await tick();
  ui.press("Save paths");
  for (let i = 0; i < 10 && !calls.length; i++) await tick();
  assert.equal(calls.length, 1);
  const [call] = calls;
  assert.ok(call);
  assert.equal(
    call.workRoot,
    undefined,
    "an untouched work root is not written, so a portable install stays portable",
  );
  assert.equal(call.scratchRoot, `${ROOT}/custom/runs`);
  assert.equal(call.logRoot, undefined, "an untouched class is not written at all");
  for (let i = 0; i < 10 && !ui.query("Save paths")?.props.disabled; i++) await tick();
  assert.match(ui.text(), /Saved\. Applies on the next service start\./);
  ui.update(h("View"));
});

void test("an environment-sourced path reads as in force and is never written by a save", async () => {
  const calls: WorkStorageInput[] = [];
  // The stored settings hold no scratch path; an environment override puts one in force.
  const envState = state();
  const ui = await panel({
    state: {
      ...envState,
      scratchRoot: `${ROOT}/env/runs`,
      overrides: { ...envState.overrides, scratchRoot: null },
    },
    save: async (input: WorkStorageInput) => {
      calls.push(input);
      return state({ logRoot: input.logRoot ?? null });
    },
  });
  assert.equal(
    ui.get("Run scratch").props.value,
    "",
    "the field holds the stored value, not the variable's",
  );
  assert.equal(ui.get("Run scratch").props.placeholder, `${ROOT}/env/runs`);
  assert.match(ui.text(), /In force: .*env\/runs/);
  ui.type("Logs", `${ROOT}/custom/logs`);
  await tick();
  ui.press("Save paths");
  for (let i = 0; i < 10 && !calls.length; i++) await tick();
  assert.equal(calls.length, 1);
  const [call] = calls;
  assert.ok(call);
  assert.equal(call.logRoot, `${ROOT}/custom/logs`);
  assert.equal(
    Object.hasOwn(call, "scratchRoot"),
    false,
    "the environment value never becomes a saved path",
  );
  assert.equal(Object.hasOwn(call, "buildsRoot"), false, "untouched classes are not written");
  ui.update(h("View"));
});

void test("a refused path is explained on the page and marks the control that was refused", async () => {
  const ui = await panel({
    save: async () => {
      throw new Error("scratchRoot must be inside workRoot (/workspace/volume)");
    },
  });
  ui.type("Run scratch", "/elsewhere/runs");
  await tick();
  ui.press("Save paths");
  const alerts = () => ui.ofType("Text").filter((node) => node.props.accessibilityRole === "alert");
  for (let i = 0; i < 10 && !alerts().length; i++) await tick();
  assert.equal(alerts().length, 1);
  assert.match(textOf(required(alerts()[0], "the alert")), /scratchRoot must be inside workRoot/);
  assert.notEqual(
    ui.get("Run scratch").props.style.borderColor,
    ui.get("Logs").props.style.borderColor,
    "the refused control carries the danger border",
  );
  assert.doesNotMatch(ui.text(), /Saved\./, "a refused save never reads as saved");
  ui.update(h("View"));
});

void test("Reset paths restores every class default and keeps the work root", async () => {
  const calls: WorkStorageInput[] = [];
  const ui = await panel({
    state: state({
      scratchRoot: `${ROOT}/custom/runs`,
      logRoot: `${ROOT}/custom/logs`,
    }),
    save: async (input: WorkStorageInput) => {
      calls.push(input);
      return state();
    },
  });
  assert.equal(ui.get("Run scratch").props.value, `${ROOT}/custom/runs`);
  ui.press("Reset paths");
  for (let i = 0; i < 10 && !calls.length; i++) await tick();
  assert.deepEqual(calls[0], {
    scratchRoot: null,
    logRoot: null,
    buildsRoot: null,
  });
  ui.update(h("View"));
});

void test("Storage renders database and configuration backup summaries with issue counts and retention", async () => {
  const rustState = workStorageStateSchema.parse({
    workRoot: `${ROOT}/worktrees/nucleus`,
    scratchRoot: `${ROOT}/scratch/nucleus`,
    logRoot: `${ROOT}/logs/nucleus`,
    buildsRoot: `${ROOT}/builds/nucleus`,
    home: "/workspace/home/engine",
    placement: "internal",
    activePlacement: "internal",
    databaseRoot: "/workspace/home/engine/db",
    overrides: {
      workRoot: null,
      scratchRoot: null,
      logRoot: null,
      buildsRoot: null,
    },
    retention: { keepNewest: 8, maxAgeDays: 14 },
    backups: {
      verified: 4,
      newestAt: "2026-11-28T12:00:00Z",
      issues: 1,
    },
    configBackups: {
      verified: 3,
      newestAt: "2026-11-28T11:30:00Z",
      issues: 0,
    },
    appliesOnRestart: true,
  });
  const ui = await panel({ state: rustState });
  const dbSummary = textOf(
    ui.ofType("Text").find((node) => node.props.accessibilityLabel === "Database backups")!,
  );
  const cfgSummary = textOf(
    ui.ofType("Text").find((node) => node.props.accessibilityLabel === "Configuration backups")!,
  );
  assert.equal(
    dbSummary,
    "Database backups: 4 verified · newest 2026-11-28T12:00:00Z · 1 could not be verified · 24 six-hourly · 14 daily · 8 weekly",
  );
  assert.equal(
    cfgSummary,
    "Configuration backups: 3 verified · newest 2026-11-28T11:30:00Z · keeps the newest 8, up to 14 days old",
  );
  ui.update(h("View"));
});

void test("an unsaved storage draft survives a refresh and an unrelated save through the Rust adapter", async () => {
  const { createRustAdapter } = await import("../client/web/rust-adapter");
  const { createRustApi } = await import("../client/web/rust-api");
  const contracts = await import("../shared/board-contracts");
  let revision = 1;
  let stored = {
    enabled: true,
    workRoot: null as string | null,
    scratchRoot: null as string | null,
    logRoot: null as string | null,
    buildsRoot: null as string | null,
    placement: "internal" as string | null,
    retention: { keepNewest: 5, maxAgeDays: null as number | null },
  };
  const writes: Array<{ revision: string; value: typeof stored }> = [];
  const payload = () => ({
    settings: { value: stored, revision: String(revision), configured: true },
    active: {
      databaseRoot: "/e/db",
      workRoot: "/e/work",
      backupRoot: "/e/backups",
      scratchRoot: "/e/scratch",
      logRoot: "/e/logs",
      buildsRoot: "/e/builds",
      placement: "internal",
    },
    backups: { complete: true, issues: 0, verified: [] },
    configBackups: { complete: true, issues: 0, verified: [] },
  });
  const writeBody = z.object({
    revision: z.string(),
    value: z.object({
      enabled: z.boolean(),
      workRoot: z.string().nullable(),
      scratchRoot: z.string().nullable(),
      logRoot: z.string().nullable(),
      buildsRoot: z.string().nullable(),
      placement: z.string().nullable(),
      retention: z.object({
        keepNewest: z.number(),
        maxAgeDays: z.number().nullable(),
      }),
    }),
  });
  const fetcher = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input).replace("/api/engine", "");
    if (path === "/settings/storage" && (init?.method ?? "GET") === "GET")
      return jsonResponse(payload());
    if (path === "/settings/storage" && init?.method === "PUT") {
      const body = writeBody.parse(JSON.parse(String(init.body)));
      assert.equal(body.revision, String(revision));
      writes.push(body);
      stored = body.value;
      revision++;
      return jsonResponse(payload());
    }
    return jsonResponse({ error: `unexpected ${path}` }, 404);
  }) as typeof fetch;
  const adapter = createRustAdapter(createRustApi(fetcher));
  const save = (input: WorkStorageInput) => adapter.rpc(contracts.saveWorkStorage, input);
  const { StoragePanel } = await import("../client/storage-settings");
  let current = await adapter.rpc(contracts.workStorage, {});
  const render = () =>
    h(StoragePanel, {
      c: dark,
      state: current,
      loading: false,
      loadError: null,
      inset: 16,
      save,
    });
  const ui = mount(render());
  try {
    const draft = "/e/work/custom/runs";
    ui.type("Run scratch", draft);
    await tick();
    // A refresh re-reads the same stored values under a new identity.
    current = await adapter.rpc(contracts.workStorage, {});
    ui.update(render());
    assert.equal(ui.get("Run scratch").props.value, draft, "the draft survives a refresh");
    assert.equal(ui.query("Save paths")?.props.disabled, false, "still dirty after the refresh");
    // Another writer saved a log path meanwhile: the untouched field adopts
    // it, the scratch draft stays.
    await save({ logRoot: "/e/work/custom/logs" });
    current = await adapter.rpc(contracts.workStorage, {});
    ui.update(render());
    assert.equal(
      ui.get("Logs").props.value,
      "/e/work/custom/logs",
      "an untouched field adopts the newly saved value",
    );
    assert.equal(ui.get("Run scratch").props.value, draft, "the draft is still kept");
    // Changing placement saves immediately, but is not the path draft's save:
    // the draft survives it too.
    ui.press("Placement, Internal");
    ui.press("Placement: Barge");
    for (let i = 0; i < 20 && stored.placement !== "barge"; i++) await tick();
    assert.equal(stored.placement, "barge");
    assert.equal(ui.get("Run scratch").props.value, draft, "the draft survives a placement save");
    // Saving writes the draft on the wire.
    const writesBefore = writes.length;
    ui.press("Save paths");
    for (let i = 0; i < 20 && writes.length === writesBefore; i++) await tick();
    assert.equal(writes.length, writesBefore + 1, "one storage write for the path save");
    assert.equal(writes.at(-1)?.value.scratchRoot, draft, "the draft reached the wire");
    assert.equal(writes.at(-1)?.value.logRoot, "/e/work/custom/logs");
    current = await adapter.rpc(contracts.workStorage, {});
    ui.update(render());
    assert.equal(ui.get("Run scratch").props.value, draft, "the saved value is adopted");
    assert.equal(ui.query("Save paths")?.props.disabled, true, "clean once saved");
  } finally {
    ui.update(h("View"));
  }
});

void test("saving storage adopts the PUT domain state without a post-write inventory GET and reports inventory freshness separately", async () => {
  const { createRustAdapter } = await import("../client/web/rust-adapter");
  const { createRustApi } = await import("../client/web/rust-api");
  const contracts = await import("../shared/board-contracts");
  let revision = 1;
  let stored = {
    enabled: true,
    workRoot: null as string | null,
    scratchRoot: null as string | null,
    logRoot: null as string | null,
    buildsRoot: null as string | null,
    placement: "internal" as "internal" | "barge",
    retention: { keepNewest: 5, maxAgeDays: null as number | null },
  };
  let failInventoryGet = false;
  let scheduledScanFailed = false;
  let putCount = 0;
  let getsAfterPut = 0;
  const domainView = (backupRoot = "/e/backups") => ({
    settings: { value: stored, revision: String(revision), configured: true },
    active: {
      home: "/e",
      placement: "internal" as const,
      bargePaths: {},
      databaseRoot: "/e/db",
      workRoot: "/e/work",
      backupRoot,
      scratchRoot: "/e/scratch",
      logRoot: "/e/logs",
      buildsRoot: "/e/builds",
    },
  });
  const getView = () => ({
    ...domainView(scheduledScanFailed ? "Scheduled archives unavailable" : "/e/backups"),
    backups: scheduledScanFailed
      ? { complete: false, issues: 1, verified: [] }
      : {
          complete: true,
          issues: 0,
          verified: [{ id: "b1", createdAt: "2026-12-10T10:00:00Z" }],
        },
    configBackups: {
      complete: true,
      issues: 0,
      verified: [{ id: "c1", createdAt: "2026-12-10T09:00:00Z" }],
    },
  });
  const putBodySchema = z.object({
    revision: z.string(),
    value: z.object({
      enabled: z.boolean(),
      workRoot: z.string().nullable(),
      scratchRoot: z.string().nullable(),
      logRoot: z.string().nullable(),
      buildsRoot: z.string().nullable(),
      placement: z.enum(["internal", "barge"]),
      retention: z.object({
        keepNewest: z.number(),
        maxAgeDays: z.number().nullable(),
      }),
    }),
  });
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input).replace("/api/engine", "");
    const method = init?.method ?? "GET";
    if (path === "/settings/storage" && method === "GET") {
      if (putCount > 0) getsAfterPut += 1;
      if (failInventoryGet) {
        return jsonResponse({ error: "inventory directory offline" }, 503);
      }
      return jsonResponse(getView());
    }
    if (path === "/settings/storage" && method === "PUT") {
      const body = putBodySchema.parse(JSON.parse(String(init?.body)));
      assert.equal(body.revision, String(revision));
      stored = body.value;
      revision += 1;
      putCount += 1;
      failInventoryGet = true;
      // Real Rust PUT /settings/storage returns storage_view without backups/configBackups.
      return jsonResponse(domainView());
    }
    return jsonResponse({ error: `unexpected ${method} ${path}` }, 404);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const save = (input: WorkStorageInput) => adapter.rpc(contracts.saveWorkStorage, input);
  const { StoragePanel } = await import("../client/storage-settings");
  let current = await adapter.rpc(contracts.workStorage, {});
  let loadError: Error | null = null;
  const render = () =>
    h(StoragePanel, {
      c: dark,
      state: current,
      loading: false,
      loadError,
      inset: 16,
      save,
    });
  const ui = mount(render());
  try {
    const customScratch = "/e/work/custom/runs";
    ui.type("Run scratch", customScratch);
    await tick();
    ui.press("Save paths");
    for (let i = 0; i < 20 && putCount === 0; i++) await tick();
    for (let i = 0; i < 20 && !ui.text().includes("Saved."); i++) await tick();
    assert.equal(getsAfterPut, 0, "saving adopts PUT response without requiring a post-PUT GET");
    assert.equal(
      ui.query("Save paths")?.props.disabled,
      true,
      "committed write clears dirty state",
    );
    assert.match(ui.text(), /Saved\. Applies on the next service start\./);
    assert.equal(
      ui.ofType("Text").filter((node) => node.props.accessibilityRole === "alert").length,
      0,
      "committed write shows no error alert",
    );
    assert.match(ui.text(), /Database backups: 1 verified/);
    assert.match(
      textOf(ui.get("Backup inventory freshness")),
      /Backup inventory was not refreshed with this save; showing the previous check\./,
    );

    // Direct adapter save adopts PUT's active roots even when the pre-PUT GET had an unavailable archive scan.
    failInventoryGet = false;
    scheduledScanFailed = true;
    const savedPlacement = await save({ placement: "barge" });
    assert.equal(savedPlacement.placement, "barge");
    assert.equal(savedPlacement.workRoot, "/e/work");
    assert.equal(savedPlacement.scratchRoot, "/e/scratch");
    assert.deepEqual(savedPlacement.inventoryStatus, { state: "stale" });

    // A separate inventory refresh failure does not discard the saved domain state or report a load/save failure.
    current = savedPlacement;
    failInventoryGet = true;
    try {
      await adapter.rpc(contracts.workStorage, {});
      assert.fail("expected inventory GET failure");
    } catch (error) {
      assert.ok(error instanceof Error);
      loadError = error;
    }
    ui.update(render());
    assert.match(ui.text(), /Saved\. Applies on the next service start\./);
    assert.ok(
      ui.query("Placement, Barge"),
      "saved placement stays rendered across refresh failure",
    );
    assert.doesNotMatch(ui.text(), /Couldn't load the storage paths/);
    const freshnessAlert = ui.get("Backup inventory freshness");
    assert.equal(freshnessAlert.props.accessibilityRole, "alert");
    assert.match(
      textOf(freshnessAlert),
      /Backup inventory could not be refreshed: .*inventory directory offline/,
    );

    // An incomplete server inventory scan is reported separately from path saves.
    failInventoryGet = false;
    loadError = null;
    current = await adapter.rpc(contracts.workStorage, {});
    ui.update(render());
    assert.deepEqual(current.inventoryStatus, { state: "incomplete" });
    assert.match(
      textOf(ui.get("Backup inventory freshness")),
      /Backup inventory scan was incomplete; counts may be partial\./,
    );

    // A healthy inventory refresh clears the freshness note.
    scheduledScanFailed = false;
    current = await adapter.rpc(contracts.workStorage, {});
    ui.update(render());
    assert.deepEqual(current.inventoryStatus, { state: "fresh" });
    assert.equal(ui.query("Backup inventory freshness"), undefined);
  } finally {
    ui.update(h("View"));
  }
});

void test("a Rust storage view through the adapter renders exactly its live path rows, with the worktree root as Worktrees", async () => {
  const { createRustAdapter } = await import("../client/web/rust-adapter");
  const { createRustApi } = await import("../client/web/rust-api");
  const contracts = await import("../shared/board-contracts");
  const { StoragePanel } = await import("../client/storage-settings");
  // The shape `storage_view` (settings.rs) and the GET handler emit: `home` is set,
  // so the work root is the worktree root and the page labels it Worktrees.
  const home = "/workspace/home/engine";
  const live = {
    workRoot: `${ROOT}/worktrees/nucleus`,
    scratchRoot: `${ROOT}/scratch/nucleus`,
    logRoot: `${ROOT}/logs/nucleus`,
    buildsRoot: `${ROOT}/builds/nucleus`,
  };
  const stored = {
    enabled: true,
    placement: "internal" as const,
    workRoot: null,
    scratchRoot: null,
    logRoot: null,
    buildsRoot: null,
    retention: { keepNewest: 8, maxAgeDays: 14 },
  };
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input).replace("/api/engine", "");
    if (path === "/settings/storage" && (init?.method ?? "GET") === "GET")
      return jsonResponse({
        settings: { revision: "1", configured: true, value: stored },
        active: {
          home,
          placement: "internal",
          bargePaths: {},
          databaseRoot: `${home}/db`,
          backupRoot: `${ROOT}/archives/nucleus-backups`,
          ...live,
        },
        backups: {
          complete: true,
          issues: 0,
          verified: [{ id: "b1", createdAt: "2026-12-10T10:00:00Z" }],
        },
        configBackups: {
          complete: true,
          issues: 0,
          verified: [{ id: "c1", createdAt: "2026-12-10T09:00:00Z" }],
        },
      });
    return jsonResponse({ error: `unexpected ${path}` }, 404);
  };
  const adapter = createRustAdapter(createRustApi(fetcher));
  const current = await adapter.rpc(contracts.workStorage, {});
  const ui = mount(
    h(StoragePanel, {
      c: dark,
      state: current,
      loading: false,
      loadError: null,
      inset: 16,
      save: async () => current,
    }),
  );
  try {
    assert.deepEqual(
      ui
        .ofType("TextInput")
        .map((node) => String(node.props.accessibilityLabel))
        .sort((a, b) => a.localeCompare(b)),
      ["Build output", "Logs", "Run scratch", "Worktrees"],
      "exactly the live path rows the Rust view reports",
    );
    assert.equal(ui.get("Worktrees").props.placeholder, live.workRoot);
    assert.equal(ui.get("Run scratch").props.placeholder, live.scratchRoot);
    assert.equal(ui.get("Logs").props.placeholder, live.logRoot);
    assert.equal(ui.get("Build output").props.placeholder, live.buildsRoot);
    assert.equal(ui.query("Work root"), undefined, "a home-state engine has no Work root row");
  } finally {
    ui.update(h("View"));
  }
});
