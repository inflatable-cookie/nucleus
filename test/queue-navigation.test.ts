import { test } from "node:test";
import assert from "node:assert/strict";
import { headerControls, settingsViews } from "../shared/queue-navigation";
import { inboxViews } from "../shared/inbox-board";

// The rendered board, its header and the Settings tabs are asserted by
// workspace-board, board-queue-controls and settings-navigation-ui.

test("the menu is Planning, Needs you, Leads, Papercuts, Queue, Working, In review and Closing; QA runs is not a board view", () => {
  assert.deepEqual(
    inboxViews.map((view) => view.label),
    [
      "Planning",
      "Needs you",
      "Leads",
      "Papercuts",
      "Queue",
      "Working",
      "In review",
      "Closing",
    ],
  );
});

test("header controls expose icon-only Settings, Refresh and Pause or Resume in order", () => {
  const running = headerControls(false, true, false);
  assert.deepEqual(
    running.map((control) => [control.icon, control.label]),
    [
      ["Settings", "Settings"],
      ["RefreshCw", "Refresh"],
      ["Pause", "Pause and drain"],
    ],
  );
  assert.equal(running[2].disabled, false);
  const paused = headerControls(true, true, false);
  assert.deepEqual(
    [paused[2].icon, paused[2].label],
    ["Play", "Resume orchestration"],
  );
  assert.equal(headerControls(false, false, false)[2].disabled, true);
  assert.equal(headerControls(false, true, true)[1].disabled, true);
});

test("Settings keeps shared sections and the operator GitHub section behind the same tab row", () => {
  // Projects replaces Repositories (lane nucleus-ui, task 946); Subscriptions folded into Profiles (nucleus#963);
  // Hosts holds the host catalogue and the default host picker (nucleus#1325); Hosts sits after Projects (nucleus#1494).
  // Storage is its own page (nucleus#1526) and holds backups (Spec 070 ruling 17).
  // Telemetry and standalone Backups screens were removed under Spec 070 rulings 16, 17 and 53.
  assert.equal(settingsViews.length, 8);
  assert.deepEqual(
    settingsViews.map((view) => view.label),
    [
      "Dispatch limits",
      "Profiles",
      "Projects",
      "Hosts",
      "Storage",
      "GitHub",
      "MCP Tokens",
      "Devices",
    ],
  );
  assert.deepEqual(
    settingsViews.map((view) => view.short),
    [
      "Limits",
      "Profiles",
      "Projects",
      "Hosts",
      "Storage",
      "GitHub",
      "MCP",
      "Devices",
    ],
  );
  const operator = settingsViews.filter(
    ({ id }) =>
      id !== "github-accounts" && id !== "mcp-tokens" && id !== "devices",
  );
  for (const views of [operator, [...settingsViews]]) {
    assert.ok(
      views.reduce((sum, { short }) => sum + short.length, 0) <= 52,
      "the visible short labels fit one line",
    );
  }
});

test("Backups and Telemetry are not Settings sections", () => {
  const sectionIds: ReadonlySet<string> = new Set(settingsViews.map((view) => view.id));
  assert.equal(sectionIds.has("backups"), false);
  assert.equal(sectionIds.has("telemetry"), false);
});

test("open-task predicate keeps terminal tasks with either origin error", async () => {
  const { isOpenTask } = await import("../shared/queue-navigation");
  assert.equal(isOpenTask({ phase: "cancelled" }), false);
  assert.equal(
    isOpenTask({ phase: "done", originLookupError: "unavailable" }),
    true,
  );
  assert.equal(isOpenTask({ phase: "done", originError: "unavailable" }), true);
  assert.equal(isOpenTask({ phase: "queued" }), true);
});

test("the board starts on Projects only when that view is available on the full board", async () => {
  const { initialBoardView } = await import("../shared/queue-navigation");
  assert.equal(initialBoardView(true, false), "projects");
  assert.equal(initialBoardView(true, true), "needs");
  assert.equal(initialBoardView(false, false), "needs");
});
