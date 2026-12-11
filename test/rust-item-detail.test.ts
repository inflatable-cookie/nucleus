/**
 * The lead and papercut view (Spec 071, "Leads and papercuts") mounted on the board's
 * real Rust planning adapter, once per state in the approved mockup. The engine
 * stand-in serves the stored item, list and history shapes and keeps the store's
 * transition rules, so each action is checked by what the engine received and
 * what the view shows after reading the item back.
 */
import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { mount, installNativeStubs } from "./support/render";
import { waitFor } from "./support/fixtures";
import { planningEngine, requestedVersion, type StoredItem } from "./support/rust-planning-engine";
import type { RustTask } from "../client/web/rust-board";

const DAY = 86_400_000;
const HOUR = 3_600_000;
const now = Date.now();

const colors = {
  accent: "#346cf1",
  accentForeground: "#ffffff",
  surface0: "#000000",
  surface1: "#111111",
  surface2: "#1c1c1c",
  border: "#333333",
  foreground: "#f5f5f5",
  foregroundMuted: "#818181",
  foregroundLabel: "#8f8f8f",
  statusSuccess: "#19bc7d",
  statusWarning: "#e8a33d",
  statusDanger: "#ef5b5b",
} as never;

let modules:
  | Promise<
      [
        typeof import("../client/records/rust-item"),
        typeof import("../client/web/rust-adapter"),
        typeof import("../client/web/rust-api"),
        typeof import("../client/web/shell"),
      ]
    >
  | undefined;
const load = () => {
  if (!modules) {
    installNativeStubs();
    modules = (async () => {
      const loaded = await Promise.all([
        import("../client/records/rust-item"),
        import("../client/web/rust-adapter"),
        import("../client/web/rust-api"),
        import("../client/web/shell"),
      ]);
      const { bindBoardShell } = await import("../client/shell");
      bindBoardShell({ ...loaded[3], Icon: () => null });
      return loaded;
    })();
  }
  return modules;
};

const mounted: Array<() => void> = [];
afterEach(() => {
  for (const unmount of mounted.splice(0)) unmount();
});

const lead = (over: Partial<StoredItem> & Pick<StoredItem, "id" | "title">): StoredItem =>
  ({
    kind: "lead",
    author: "planner",
    // A lead's body is its task brief: the service admits it with the complexity it declares.
    body: "---\nqueue:\n  complexity: high\n---\n\nMarkers lose work when the network drops.\n\n- Queue in the browser\n- Replay in order",
    lanes: ["marking-hub"],
    state: "open",
    ...over,
  }) as StoredItem;
const papercut = (over: Partial<StoredItem> & Pick<StoredItem, "id" | "title">): StoredItem =>
  ({
    kind: "papercut",
    author: "planner",
    body: "The Activity tab fails to parse.",
    lanes: [],
    state: "open",
    ...over,
  }) as StoredItem;

const reviewingTask = {
  identity: {
    id: "t-promoted",
    reference: "alder-v2#1203",
    repository: "example/alder-v2",
    base: "main",
  },
  reference: "alder-v2#1203",
  title: "Learner-effort mapping for practice sets",
  phase: "reviewing",
  stateLabel: "Reviewing",
  attention: "active",
  wait: null,
  question: null,
  hold: null,
  stateSinceMs: now - HOUR,
  createdAtMs: now - 3 * HOUR,
  lifecycle: {
    steps: [
      {
        key: "queued",
        label: "Queued",
        state: "done",
        tone: "success",
        visits: [{ enteredAtMs: now - 3 * HOUR, leftAtMs: now - 3 * HOUR + 180_000 }],
      },
      {
        key: "working",
        label: "Working",
        state: "done",
        tone: "success",
        visits: [{ enteredAtMs: now - 3 * HOUR + 180_000, leftAtMs: now - HOUR }],
      },
      {
        key: "review",
        label: "Review",
        state: "current",
        tone: "accent",
        visits: [{ enteredAtMs: now - HOUR, leftAtMs: null }],
      },
      { key: "merge", label: "Merge", state: "todo", tone: "muted", visits: [] },
      { key: "close", label: "Close", state: "todo", tone: "muted", visits: [] },
    ],
  },
} as unknown as RustTask;

async function open(
  engine: ReturnType<typeof planningEngine>,
  id: string,
  project: string,
  kind: "lead" | "papercut",
  options: { task?: RustTask; fetcher?: typeof fetch } = {},
) {
  const [{ RustItemDialog }, { createRustAdapter }, { createRustApi }, web] = await load();
  const adapter = createRustAdapter(createRustApi(options.fetcher ?? engine.fetcher));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const openedTasks: string[] = [];
  const h = React.createElement;
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(web.WebContext.Provider, {
        value: { transport: adapter, settings: false },
        children: h(RustItemDialog, {
          id,
          project,
          kind,
          inline: true,
          c: colors,
          onClose: () => {},
          laneName: (project: string, key: string) =>
            project === "alder" && key === "marking-hub" ? "Marking Hub for December" : key,
          badge: () => null,
          task: (taskId: string) =>
            options.task && taskId === options.task.identity.id ? options.task : undefined,
          onOpenTask: (taskId: string) => openedTasks.push(taskId),
        }),
      }),
    }),
  );
  mounted.push(() => {
    ui.update(h(React.Fragment));
    client.clear();
  });
  await waitFor(() => Boolean(ui.query(/^State: /)), 5000, `${id} loads`);
  return { ui, openedTasks };
}

const state = (ui: ReturnType<typeof mount>) =>
  String(ui.query(/^State: /)?.props.accessibilityLabel);
const panels = (ui: ReturnType<typeof mount>) =>
  ["Send to planner", "Parked", "Completed", "Deprecated"].filter((name) => ui.query(name));
const footer = (ui: ReturnType<typeof mount>) =>
  ui
    .all(/^(Park|Open drop for) (lead|papercut)$/)
    .map((node) => node.props.accessibilityLabel as string);

void test("lead · open: Send to planner has one button with no repository or complexity selects, then shows With planner since and Send again", async () => {
  const engine = planningEngine();
  const recipient = "01adc496-18f0-4b9e-a22c-d1acb7facdab";
  engine.setRecipient("alder", recipient);
  engine.setThreadTitle(recipient, "Alder planner");
  engine.seed(
    "alder",
    lead({
      id: "i-offline",
      title: "Offline marking queue",
      repositories: ["example/alder-v2", "example/dairy"],
    }),
    {
      actor: "planner",
      atMs: now - 2 * DAY,
    },
  );
  const { ui } = await open(engine, "i-offline", "alder", "lead");
  assert.equal(state(ui), "State: Open");
  assert.deepEqual(panels(ui), ["Send to planner"]);
  assert.deepEqual(footer(ui), ["Park lead", "Open drop for lead"]);
  assert.equal(ui.query(/^Repository, /), undefined, "no repository select");
  assert.equal(ui.query(/^Complexity, /), undefined, "no complexity select");
  assert.ok(ui.query("About sending to planner help"), "help tip explains what the planner does");
  assert.match(ui.text(), /Alder/);
  assert.match(ui.text(), /Marking Hub for December/);
  assert.match(ui.text(), /example\/alder-v2, example\/dairy/);
  const version = engine.item("alder", "i-offline").version;
  ui.press("Send lead to planner");
  await waitFor(() => /With planner since /.test(ui.text()), 4000, "with planner shown");
  assert.deepEqual(engine.writes, [
    {
      method: "POST",
      path: "/planning/alder/items/i-offline/assess",
      body: { version },
    },
  ]);
  assert.equal(state(ui), "State: Open", "item stays open until the planner drops or promotes it");
  assert.match(ui.text(), /Alder planner/);
  assert.doesNotMatch(ui.text(), new RegExp(recipient));
  ui.press("Activity, collapsed");
  assert.ok(ui.query("Activity, expanded"), "Activity is open");
  assert.ok(
    ui.text().split("Alder planner").length >= 3,
    "activity repeats the readable recipient label",
  );
  assert.doesNotMatch(ui.text(), new RegExp(recipient));
  ui.all(recipient).forEach((node) => node.props.onHoverIn());
  assert.match(ui.text(), new RegExp(recipient));
  assert.ok(ui.query("Send lead to planner again"), "Send again offered after first send");
  // Sending again sends at the new version and records a second entry.
  const nextVersion = engine.item("alder", "i-offline").version;
  ui.press("Send lead to planner again");
  await waitFor(() => engine.writes.length === 2, 4000, "second send");
  assert.deepEqual(engine.writes.at(-1), {
    method: "POST",
    path: "/planning/alder/items/i-offline/assess",
    body: { version: nextVersion },
  });
});

void test("papercut · open: the panel shows why no planner can start, until the message reaches one", async () => {
  const cause = "Can't start a planner: no T3 project matches example/orchard-web";
  const item = papercut({ id: "i-cold", title: "No planner yet" });
  // An outcome names the history entry of its send: the second one here, after filing.
  const blocked = [
    {
      actor: "Operator",
      atMs: now - 3 * HOUR,
      action: "assess",
      item,
      recipient: "new planner thread",
    },
    { actor: "Nucleus", atMs: now - 2 * HOUR, action: "assess_blocked", item, cause, send: 2 },
  ];
  const engine = planningEngine();
  engine.seed("orchard", item, { actor: "planner", atMs: now - DAY }, blocked);
  const { ui } = await open(engine, "i-cold", "orchard", "papercut");
  assert.match(ui.text(), /With planner since /);
  assert.ok(ui.text().includes(cause), "the cause is under With planner since");
  assert.ok(ui.query("Send papercut to planner again"));
  ui.press("Activity, collapsed");
  assert.match(ui.text(), /Planner not started/);

  const reached = planningEngine();
  reached.seed("orchard", item, { actor: "planner", atMs: now - DAY }, [
    ...blocked,
    { actor: "Nucleus", atMs: now - HOUR, action: "assess_reached", item, send: 2 },
  ]);
  const later = await open(reached, "i-cold", "orchard", "papercut");
  assert.match(later.ui.text(), /With planner since /);
  assert.ok(!later.ui.text().includes(cause), "a resolved cause leaves the panel");
});

void test("papercut · open: an earlier send's progress never replaces the latest send's result", async () => {
  const item = papercut({ id: "i-again", title: "Sent twice" });
  const earlier = "Can't start a planner: T3's model list hasn't arrived yet";
  const latest = "Can't start a planner: no T3 project matches example/orchard-web";
  const sent = (atMs: number) => ({
    actor: "Operator",
    atMs,
    action: "assess",
    item,
    recipient: "new planner thread",
  });
  const progress = (atMs: number, send: number, cause?: string) => ({
    actor: "Nucleus",
    atMs,
    action: cause ? "assess_blocked" : "assess_reached",
    item,
    send,
    cause,
  });
  // History sequences: filed 1, first send 2, its wait 3, Send again 4, its refusal 5.
  const interleaved = [
    sent(now - 5 * HOUR),
    progress(now - 4 * HOUR, 2, earlier),
    sent(now - 3 * HOUR),
    progress(now - 2 * HOUR, 4, latest),
  ];
  for (const after of [
    progress(now - HOUR, 2),
    progress(now - HOUR, 2, "Can't start a planner: T3 rejected the new thread"),
  ]) {
    const engine = planningEngine();
    engine.seed("orchard", item, { actor: "planner", atMs: now - DAY }, [...interleaved, after]);
    const { ui } = await open(engine, "i-again", "orchard", "papercut");
    assert.ok(ui.text().includes(latest), "the latest send's cause stays");
    assert.ok(!ui.text().includes(earlier) && !ui.text().includes("rejected the new thread"));
    mounted.pop()!();
  }
});

void test("lead · open: a stale view refuses Send to planner and reloads", async () => {
  const engine = planningEngine();
  engine.seed("alder", lead({ id: "i-stale", title: "Stale lead" }), {
    actor: "planner",
    atMs: now - DAY,
  });
  const { ui } = await open(engine, "i-stale", "alder", "lead");
  engine.editElsewhere("alder", "i-stale", { title: "Updated lead" });
  ui.press("Send lead to planner");
  await waitFor(() => /changed since you opened it/.test(ui.text()), 4000, "refusal said");
  assert.match(ui.text(), /Updated lead/);
  assert.equal(ui.query("Send lead to planner again"), undefined);
});

void test("papercut · open: Send to planner records new planner thread when no planner is live", async () => {
  const engine = planningEngine();
  engine.seed(
    "orchard",
    papercut({ id: "i-web", title: "Web only", repositories: ["example/orchard-web"] }),
    { actor: "planner", atMs: now - HOUR },
  );
  const { ui } = await open(engine, "i-web", "orchard", "papercut");
  assert.deepEqual(panels(ui), ["Send to planner"]);
  ui.press("Send papercut to planner");
  await waitFor(() => /With planner since /.test(ui.text()), 4000, "with planner");
  assert.match(ui.text(), /new planner thread/);
});

void test("lead · parked: reason, who parked it, revisit date, Send to planner and Reopen", async () => {
  const engine = planningEngine();
  engine.setThreadTitle("Tom", "Tom");
  engine.setRecipient("alder", "planner-alder");
  const revisitAt = new Date(now + 7 * DAY).toISOString();
  const item = lead({ id: "i-fonts", title: "Self-hosted fonts", lanes: [] });
  engine.seed(
    "alder",
    { ...item, state: "parked", reason: "Waiting on Ben's type choices.", revisitAt },
    { actor: "planner", atMs: now - 6 * DAY },
    [
      {
        actor: "Tom",
        atMs: now - 4 * DAY,
        action: "park",
        item: { ...item, state: "parked", reason: "Waiting on Ben's type choices.", revisitAt },
      },
    ],
  );
  const { ui } = await open(engine, "i-fonts", "alder", "lead");
  assert.equal(state(ui), "State: Parked");
  assert.deepEqual(panels(ui), ["Send to planner", "Parked"]);
  assert.match(ui.text(), /Waiting on Ben's type choices\./);
  assert.match(ui.text(), /Tom/);
  assert.match(ui.text(), /In 7 days/);
  assert.deepEqual(footer(ui), ["Open drop for lead"], "a parked item drops but does not park");
  ui.press("Send lead to planner");
  await waitFor(() => /With planner since /.test(ui.text()), 4000, "parked item sent to planner");
  assert.equal(state(ui), "State: Parked");
  const version = engine.item("alder", "i-fonts").version;
  ui.press("Reopen lead");
  await waitFor(() => state(ui) === "State: Open", 4000, "reopened");
  assert.deepEqual(engine.writes.at(-1), {
    method: "POST",
    path: "/planning/alder/items/i-fonts/reopen",
    body: { version },
  });
  assert.deepEqual(panels(ui), ["Send to planner"]);
});

void test("lead · promoted: the linked task card opens the task; the body collapses", async () => {
  const engine = planningEngine();
  engine.setThreadTitle("Tom", "Tom");
  engine.setProjectSettings("alder", { claimedPlannerThreads: ["planner"] });
  const item = lead({
    id: "i-effort",
    title: "Learner-effort mapping",
    repositories: ["example/alder-v2"],
  });
  engine.seed(
    "alder",
    { ...item, state: "promoted", taskId: "t-promoted", taskLinks: ["t-promoted"] },
    { actor: "planner", atMs: now - 3 * DAY },
    [
      {
        actor: "Tom",
        atMs: now - 3 * HOUR,
        action: "promote",
        item: { ...item, state: "promoted", taskId: "t-promoted", taskLinks: ["t-promoted"] },
      },
    ],
  );
  const { ui, openedTasks } = await open(engine, "i-effort", "alder", "lead", {
    task: reviewingTask,
  });
  assert.equal(state(ui), "State: Promoted");
  assert.deepEqual(panels(ui), []);
  assert.match(ui.text(), /alder-v2#1203/);
  assert.match(ui.text(), /Reviewing/);
  assert.ok(ui.query("Lead, collapsed"), "the body is collapsed");
  assert.deepEqual(footer(ui), []);
  ui.press("Open task alder-v2#1203");
  assert.deepEqual(openedTasks, ["t-promoted"]);
  ui.press("Activity, collapsed");
  await waitFor(() => /Promoted\s*Tom/.test(ui.text()), 2000, "activity opens");
  assert.match(ui.text(), /Filed\s*Alder planner/);
});

void test("papercut · open: park from the footer with a reason and revisit day", async () => {
  const engine = planningEngine();
  engine.seed(
    "nucleus",
    papercut({ id: "i-routing", title: "Activity tab fails with a routing record" }),
    { actor: "planner", atMs: now - 5 * HOUR },
  );
  const { ui } = await open(engine, "i-routing", "nucleus", "papercut");
  assert.equal(state(ui), "State: Open");
  assert.deepEqual(panels(ui), ["Send to planner"]);
  assert.match(ui.text(), /What happened/);
  ui.press("Park papercut");
  await waitFor(() => Boolean(ui.query("Park reason")), 2000, "park form");
  ui.type("Park reason", "After the resolution commands land.");
  ui.type("Revisit on", "2099-01-15");
  ui.press("Park");
  await waitFor(() => state(ui) === "State: Parked", 4000, "parked");
  const park = engine.writes.at(-1)!;
  assert.equal(park.path, "/planning/nucleus/items/i-routing/park");
  assert.equal((park.body as { reason: string }).reason, "After the resolution commands land.");
  assert.equal(new Date((park.body as { revisitAt: string }).revisitAt).getFullYear(), 2099);
  assert.equal(requestedVersion(park.body), 1);
  assert.match(ui.text(), /After the resolution commands land\./);
});

void test("papercut · parked and due: warning state; changing the revisit day parks again; drop takes a disposition", async () => {
  const engine = planningEngine();
  const revisitAt = new Date(now - DAY).toISOString();
  const item = papercut({ id: "i-twice", title: "next prints the wait twice" });
  const parked = {
    ...item,
    state: "parked" as const,
    reason: "Revisit after the commands land.",
    revisitAt,
  };
  engine.seed("nucleus", parked, { actor: "planner", atMs: now - 8 * DAY }, [
    { actor: "planner", atMs: now - 6 * DAY, action: "park", item: parked },
  ]);
  const { ui } = await open(engine, "i-twice", "nucleus", "papercut");
  assert.equal(state(ui), "State: Parked · revisit due");
  assert.match(ui.text(), /Due yesterday/);
  ui.type("Revisit", "2099-03-01");
  await waitFor(() => Boolean(ui.query("Save revisit date")), 2000, "save offered");
  ui.press("Save revisit date");
  await waitFor(() => state(ui) === "State: Parked", 4000, "parked again");
  const repark = engine.writes.at(-1)!;
  assert.equal(repark.path, "/planning/nucleus/items/i-twice/park");
  assert.equal((repark.body as { reason: string }).reason, "Revisit after the commands land.");
  // The seeded history makes this item version 2 in the view, the version the re-park sends.
  assert.equal(requestedVersion(repark.body), 2);

  ui.press("Open drop for papercut");
  await waitFor(() => Boolean(ui.query(/^Disposition, /)), 2000, "drop form");
  assert.match(ui.get(/^Disposition, /).props.accessibilityLabel, /Completed/);
  ui.press(/^Disposition, /);
  ui.press("Disposition: Deprecated");
  ui.type("Note", "Superseded by the next view.");
  ui.press("Drop papercut");
  await waitFor(() => state(ui) === "State: Dropped · deprecated", 4000, "dropped");
  assert.deepEqual(engine.writes.at(-1), {
    method: "POST",
    path: "/planning/nucleus/items/i-twice/drop",
    body: { reason: "Superseded by the next view.", disposition: "deprecated", version: 3 },
  });
  assert.deepEqual(panels(ui), ["Deprecated"]);
  assert.match(ui.text(), /Superseded by the next view\./);
});

void test("papercut · dropped as completed: outcome panel with the note and who dropped it; Reopen", async () => {
  const engine = planningEngine();
  engine.setThreadTitle("Tom", "Tom");
  const item = papercut({ id: "i-count", title: "Header count includes archived tasks" });
  const dropped = {
    ...item,
    state: "dropped" as const,
    disposition: "completed" as const,
    reason: "Fixed by nucleus#1571.",
  };
  engine.seed("nucleus", dropped, { actor: "planner", atMs: now - 5 * DAY }, [
    { actor: "Tom", atMs: now - DAY, action: "drop", item: dropped },
  ]);
  const { ui } = await open(engine, "i-count", "nucleus", "papercut");
  assert.equal(state(ui), "State: Dropped · completed");
  assert.deepEqual(panels(ui), ["Completed"]);
  assert.match(ui.text(), /Fixed by nucleus#1571\./);
  assert.match(ui.text(), /Tom/);
  assert.ok(ui.query("What happened, collapsed"));
  assert.deepEqual(footer(ui), []);
  ui.press("Activity, collapsed");
  await waitFor(
    () => /Dropped as completed\s*Tom/.test(ui.text()),
    2000,
    "activity names the disposition",
  );
  ui.press("Reopen papercut");
  await waitFor(() => state(ui) === "State: Open", 4000, "reopened");
  assert.equal(engine.writes.at(-1)?.path, "/planning/nucleus/items/i-count/reopen");
});

void test("lead drop records deprecated with the note; leads offer no disposition", async () => {
  const engine = planningEngine();
  engine.seed("alder", lead({ id: "i-drop", title: "Drop me" }), {
    actor: "planner",
    atMs: now - DAY,
  });
  const { ui } = await open(engine, "i-drop", "alder", "lead");
  ui.press("Open drop for lead");
  await waitFor(() => Boolean(ui.query("Note")), 2000, "drop form");
  assert.equal(ui.query(/^Disposition, /), undefined);
  ui.type("Note", "Not worth it.");
  ui.press("Drop lead");
  await waitFor(() => state(ui) === "State: Dropped · deprecated", 4000, "dropped");
  assert.deepEqual(engine.writes.at(-1)?.body, {
    reason: "Not worth it.",
    disposition: "deprecated",
    version: 1,
  });
});

void test("edit saves at the opened version; after a refusal the saved version is shown before anything is replaced", async () => {
  const engine = planningEngine();
  engine.seed("alder", lead({ id: "i-edit", title: "Before" }), {
    actor: "planner",
    atMs: now - DAY,
  });
  const { ui } = await open(engine, "i-edit", "alder", "lead");
  const opened = engine.item("alder", "i-edit").version;
  ui.press("Edit lead");
  await waitFor(() => Boolean(ui.query("Title")), 2000, "editor");
  ui.type("Title", "After");
  // Another writer changes the body while this editor changes only the title.
  engine.editElsewhere("alder", "i-edit", { body: "The planner's newer body." });
  ui.press("Save changes");
  await waitFor(() => Boolean(ui.query("Saved version")), 4000, "saved version shown");
  assert.match(ui.text(), /changed since you opened the editor/);
  assert.equal((engine.writes.at(-1)!.body as { version: number }).version, opened);
  assert.match(ui.text(), /The planner's newer body\./, "the other writer's body is visible");
  assert.equal(ui.query("Save changes"), undefined, "no ordinary save over unseen content");
  assert.equal(
    engine.item("alder", "i-edit").body,
    "The planner's newer body.",
    "the refused save changed nothing",
  );
  // Use saved: the editor takes the stored text; saving then keeps the other writer's body.
  ui.press("Use the saved version");
  await waitFor(() => Boolean(ui.query("Save changes")), 2000, "editor rebased");
  assert.equal(ui.get("Body").props.value, "The planner's newer body.");
  ui.type("Title", "After");
  ui.press("Save changes");
  await waitFor(() => !ui.query("Title"), 4000, "saved");
  assert.deepEqual(
    {
      title: engine.item("alder", "i-edit").title,
      body: engine.item("alder", "i-edit").body,
    },
    { title: "After", body: "The planner's newer body." },
  );
});

void test("after a refusal, Replace writes the operator's draft over the version shown", async () => {
  const engine = planningEngine();
  engine.seed("nucleus", papercut({ id: "i-replace", title: "Original" }), {
    actor: "planner",
    atMs: now - DAY,
  });
  const { ui } = await open(engine, "i-replace", "nucleus", "papercut");
  ui.press("Edit papercut");
  await waitFor(() => Boolean(ui.query("Body")), 2000, "editor");
  ui.type("Body", "My rewrite.");
  engine.editElsewhere("nucleus", "i-replace", { title: "Renamed elsewhere" });
  ui.press("Save changes");
  await waitFor(() => Boolean(ui.query("Saved version")), 4000, "saved version shown");
  const shown = engine.item("nucleus", "i-replace").version;
  ui.press("Replace the saved version");
  await waitFor(() => !ui.query("Body"), 4000, "replaced");
  assert.equal((engine.writes.at(-1)!.body as { version: number }).version, shown);
  assert.equal(engine.item("nucleus", "i-replace").body, "My rewrite.");
});

void test("item authors and activity actors use engine labels with raw IDs in tooltips", async () => {
  const engine = planningEngine();
  const planner = "mcp:launch:planner-example";
  const unknown = "mcp:launch:unknown-example";
  const titled = "01adc496-18f0-4b9e-a22c-d1acb7facdab";
  engine.setThreadTitle(titled, "Longhorn papercut details view");
  engine.setThreadTitle("parked-thread", "Parked by Longhorn");
  engine.setThreadTitle("dropped-thread", "Dropped by Longhorn");
  engine.setThreadTitle("archived-thread", "Archived collaborator");
  engine.setProjectSettings("alder", { claimedPlannerThreads: [planner] });
  engine.setProjectSettings("legacy", {
    name: "Longhorn",
    archived: true,
    claimedPlannerThreads: ["mcp:launch:old-planner"],
  });
  engine.seed("alder", papercut({ id: "known-author", title: "Known author", author: planner }), {
    actor: planner,
    atMs: now,
  });
  engine.seed(
    "alder",
    papercut({ id: "unknown-author", title: "Unknown author", author: unknown }),
    { actor: unknown, atMs: now },
  );
  engine.seed("alder", papercut({ id: "titled-author", title: "Titled author", author: titled }), {
    actor: titled,
    atMs: now,
  });
  engine.seed(
    "alder",
    papercut({
      id: "archived-planner",
      title: "Archived planner",
      author: "mcp:launch:old-planner",
      authorProjectId: "legacy",
    }),
    { actor: "mcp:launch:old-planner", atMs: now },
  );
  engine.seed(
    "alder",
    papercut({ id: "operator-author", title: "Operator author", author: "operator" }),
    { actor: "operator", atMs: now },
  );
  const parkedItem = papercut({
    id: "parked-item",
    title: "Parked item",
    state: "parked",
    reason: "Later",
    revisitAt: null,
  });
  engine.seed("alder", parkedItem, { actor: planner, atMs: now - 1 }, [
    { actor: "parked-thread", atMs: now, action: "park", item: parkedItem },
  ]);
  const droppedItem = papercut({
    id: "dropped-item",
    title: "Dropped item",
    state: "dropped",
    disposition: "completed",
    reason: "Done",
  });
  engine.seed("alder", droppedItem, { actor: planner, atMs: now - 1 }, [
    { actor: "dropped-thread", atMs: now, action: "drop", item: droppedItem },
  ]);
  engine.seed(
    "alder",
    papercut({ id: "archived-title", title: "Archived title", author: "archived-thread" }),
    { actor: "archived-thread", atMs: now },
  );
  const configured = engine;
  const known = await open(configured, "known-author", "alder", "papercut");
  assert.match(known.ui.text(), /Alder planner/);
  assert.doesNotMatch(known.ui.text(), /mcp:launch:planner-example/);
  known.ui.get(planner).props.onHoverIn();
  assert.match(known.ui.text(), /mcp:launch:planner-example/);
  const fallback = await open(configured, "unknown-author", "alder", "papercut");
  assert.match(fallback.ui.text(), /Agent thread/);
  assert.doesNotMatch(fallback.ui.text(), /mcp:launch:unknown-example/);
  fallback.ui.get(unknown).props.onHoverIn();
  assert.match(fallback.ui.text(), /mcp:launch:unknown-example/);
  const oldPlanner = await open(configured, "archived-planner", "alder", "papercut");
  assert.match(oldPlanner.ui.text(), /Longhorn planner/);
  const titledItem = await open(configured, "titled-author", "alder", "papercut");
  assert.match(titledItem.ui.text(), /Longhorn papercut details view/);
  titledItem.ui.press(/Activity/);
  assert.match(titledItem.ui.text(), /Longhorn papercut details view/);
  titledItem.ui.all(titled).forEach((node) => node.props.onHoverIn());
  assert.match(titledItem.ui.text(), new RegExp(titled));
  const parked = await open(configured, "parked-item", "alder", "papercut");
  assert.match(parked.ui.text(), /Parked by Longhorn/);
  parked.ui.get("parked-thread").props.onHoverIn();
  assert.match(parked.ui.text(), /parked-thread/);
  const dropped = await open(configured, "dropped-item", "alder", "papercut");
  assert.match(dropped.ui.text(), /Dropped by Longhorn/);
  dropped.ui.get("dropped-thread").props.onHoverIn();
  assert.match(dropped.ui.text(), /dropped-thread/);
  const archivedTitle = await open(configured, "archived-title", "alder", "papercut");
  assert.match(archivedTitle.ui.text(), /Archived collaborator/);
  const operator = await open(configured, "operator-author", "alder", "papercut");
  assert.match(operator.ui.text(), /Operator/);
});

void test("drop keeps the opened version despite an intervening edit", async () => {
  const engine = planningEngine();
  const item = papercut({ id: "stale", title: "Original" });
  engine.seed("nucleus", item, { actor: "planner", atMs: now });
  const { ui } = await open(engine, "stale", "nucleus", "papercut");
  ui.press("Open drop for papercut");
  await engine.fetcher("/api/engine/planning/nucleus/items/stale", {
    method: "PUT",
    body: JSON.stringify({ version: 1, title: "Edited", body: item.body, lanes: [] }),
  });
  ui.press("Drop papercut");
  await waitFor(() => /conflict/i.test(ui.text()), 4000, "stale drop rejected");
  assert.equal(state(ui), "State: Open");
  assert.equal((engine.writes.at(-1)?.body as { version: number }).version, 1);
});

void test("an acknowledged drop retries only the failed detail refresh", async () => {
  const engine = planningEngine();
  engine.seed("nucleus", papercut({ id: "refresh", title: "Refresh" }), {
    actor: "planner",
    atMs: now,
  });
  let failHistory = false;
  const fetcher: typeof fetch = async (input, init) => {
    if (failHistory && String(input).includes("history/item/refresh")) {
      return new Response("unavailable", { status: 503 });
    }
    const response = await engine.fetcher(input, init);
    if (String(input).endsWith("/refresh/drop") && response.ok) failHistory = true;
    return response;
  };
  const { ui } = await open(engine, "refresh", "nucleus", "papercut", { fetcher });
  ui.press("Open drop for papercut");
  ui.press("Drop papercut");
  await waitFor(() => Boolean(ui.query("Retry refresh")), 4000, "refresh retry offered");
  assert.match(ui.text(), /Dropped, but the item could not be refreshed/);
  assert.equal(engine.writes.filter((write) => write.path.endsWith("/drop")).length, 1);
  failHistory = false;
  ui.press("Retry refresh");
  await waitFor(() => state(ui) === "State: Dropped · completed", 4000, "drop refreshed");
  assert.equal(engine.writes.filter((write) => write.path.endsWith("/drop")).length, 1);
});

/**
 * The item's reads after an acknowledged write: the item and its history.
 * `lose` answers 503 once the write to `suffix` (`""` for an edit) has been acknowledged,
 * until the test restores them. Writes are never answered twice.
 */
function readsLostAfter(engine: ReturnType<typeof planningEngine>, id: string, suffix: string) {
  const outage = { down: false };
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    const method = init?.method ?? "GET";
    if (
      method === "GET" &&
      outage.down &&
      (path.endsWith(`/planning/nucleus/items/${id}`) || path.endsWith(`/history/item/${id}`))
    )
      return new Response("unavailable", { status: 503 });
    const response = await engine.fetcher(input, init);
    if (method !== "GET" && response.ok && path.endsWith(`/items/${id}${suffix}`))
      outage.down = true;
    return response;
  };
  return { fetcher, outage };
}

/** Durable history events of one action on an item, read through the engine's history route. */
async function eventCount(
  engine: ReturnType<typeof planningEngine>,
  id: string,
  action: string,
  project = "nucleus",
) {
  const response = await engine.fetcher(`/api/engine/planning/${project}/history/item/${id}`);
  const rows = (await response.json()) as Array<{ action: string }>;
  return rows.filter((row) => row.action === action).length;
}

const writesTo = (engine: ReturnType<typeof planningEngine>, suffix: string) =>
  engine.writes.filter((write) => write.method !== "GET" && write.path.endsWith(suffix)).length;

void test("an acknowledged park keeps one event when the item read is lost; Retry refresh reads and never parks again", async () => {
  const engine = planningEngine();
  engine.seed("nucleus", papercut({ id: "i-park-lost", title: "Park with a lost read" }), {
    actor: "planner",
    atMs: now - HOUR,
  });
  const lost = readsLostAfter(engine, "i-park-lost", "/park");
  const { ui } = await open(engine, "i-park-lost", "nucleus", "papercut", {
    fetcher: lost.fetcher,
  });
  ui.press("Park papercut");
  await waitFor(() => Boolean(ui.query("Park reason")), 2000, "park form");
  ui.type("Park reason", "Waiting on the commands.");
  ui.press("Park");
  await waitFor(() => Boolean(ui.query("Retry refresh")), 4000, "refresh retry offered");
  assert.match(ui.text(), /Parked, but the item could not be refreshed/);
  assert.equal(ui.query("Park reason"), undefined, "the form is closed, so Park is not sent again");
  assert.equal(writesTo(engine, "/park"), 1);
  assert.equal(await eventCount(engine, "i-park-lost", "park"), 1);
  lost.outage.down = false;
  ui.press("Retry refresh");
  await waitFor(() => state(ui) === "State: Parked", 4000, "parked after the retry read");
  assert.equal(writesTo(engine, "/park"), 1, "the retry only reads");
  assert.equal(await eventCount(engine, "i-park-lost", "park"), 1);
  const reloaded = await open(engine, "i-park-lost", "nucleus", "papercut");
  assert.equal(state(reloaded.ui), "State: Parked");
  assert.equal(await eventCount(engine, "i-park-lost", "park"), 1, "a reload appends nothing");
});

void test("an acknowledged edit keeps its save when the item read is lost; the retry reads without saving again", async () => {
  const engine = planningEngine();
  engine.seed("alder", lead({ id: "i-edit-lost", title: "Before the lost read" }), {
    actor: "planner",
    atMs: now - DAY,
  });
  const lost = readsLostAfter(engine, "i-edit-lost", "");
  const { ui } = await open(engine, "i-edit-lost", "alder", "lead", { fetcher: lost.fetcher });
  ui.press("Edit lead");
  await waitFor(() => Boolean(ui.query("Title")), 2000, "editor");
  ui.type("Title", "After the lost read");
  ui.press("Save changes");
  await waitFor(() => Boolean(ui.query("Retry refresh")), 4000, "refresh retry offered");
  assert.match(ui.text(), /Saved, but the item could not be refreshed/);
  assert.equal(writesTo(engine, "/items/i-edit-lost"), 1);
  assert.equal(await eventCount(engine, "i-edit-lost", "edit", "alder"), 1);
  lost.outage.down = false;
  ui.press("Retry refresh");
  await waitFor(
    () => state(ui) === "State: Open" && /After the lost read/.test(ui.text()),
    4000,
    "edit shown after the retry",
  );
  assert.equal(engine.item("alder", "i-edit-lost").title, "After the lost read");
  assert.equal(writesTo(engine, "/items/i-edit-lost"), 1);
  assert.equal(await eventCount(engine, "i-edit-lost", "edit", "alder"), 1);
  const reloaded = await open(engine, "i-edit-lost", "alder", "lead");
  assert.equal(state(reloaded.ui), "State: Open");
  assert.match(reloaded.ui.text(), /After the lost read/);
  assert.equal(writesTo(engine, "/items/i-edit-lost"), 1, "a reload writes nothing");
  assert.equal(
    await eventCount(engine, "i-edit-lost", "edit", "alder"),
    1,
    "a reload appends nothing",
  );
});

void test("an acknowledged reopen keeps one event when the item read is lost; the retry only reads", async () => {
  const engine = planningEngine();
  const item = papercut({ id: "i-reopen-lost", title: "Reopen with a lost read" });
  const parked = { ...item, state: "parked" as const, reason: "Later.", revisitAt: null };
  engine.seed("nucleus", parked, { actor: "planner", atMs: now - 2 * DAY }, [
    { actor: "planner", atMs: now - DAY, action: "park", item: parked },
  ]);
  const lost = readsLostAfter(engine, "i-reopen-lost", "/reopen");
  const { ui } = await open(engine, "i-reopen-lost", "nucleus", "papercut", {
    fetcher: lost.fetcher,
  });
  ui.press("Reopen papercut");
  await waitFor(() => Boolean(ui.query("Retry refresh")), 4000, "refresh retry offered");
  assert.match(ui.text(), /Reopened, but the item could not be refreshed/);
  assert.equal(writesTo(engine, "/reopen"), 1);
  lost.outage.down = false;
  ui.press("Retry refresh");
  await waitFor(() => state(ui) === "State: Open", 4000, "reopened after the retry read");
  assert.equal(writesTo(engine, "/reopen"), 1);
  assert.equal(await eventCount(engine, "i-reopen-lost", "reopen"), 1);
  const reloaded = await open(engine, "i-reopen-lost", "nucleus", "papercut");
  assert.equal(state(reloaded.ui), "State: Open");
  assert.equal(writesTo(engine, "/reopen"), 1, "a reload writes nothing");
  assert.equal(await eventCount(engine, "i-reopen-lost", "reopen"), 1, "a reload appends nothing");
});

void test("an acknowledged send to planner keeps one assessment when the item read is lost", async () => {
  const engine = planningEngine();
  engine.seed("alder", lead({ id: "i-assess-lost", title: "Assess with a lost read" }), {
    actor: "planner",
    atMs: now - DAY,
  });
  const lost = readsLostAfter(engine, "i-assess-lost", "/assess");
  const { ui } = await open(engine, "i-assess-lost", "alder", "lead", {
    fetcher: lost.fetcher,
  });
  ui.press("Send lead to planner");
  await waitFor(() => Boolean(ui.query("Retry refresh")), 4000, "refresh retry offered");
  assert.match(ui.text(), /Sent to planner, but the item could not be refreshed/);
  assert.equal(writesTo(engine, "/assess"), 1);
  lost.outage.down = false;
  ui.press("Retry refresh");
  await waitFor(() => /With planner since /.test(ui.text()), 4000, "sent after the retry read");
  assert.equal(writesTo(engine, "/assess"), 1);
  assert.equal(await eventCount(engine, "i-assess-lost", "assess", "alder"), 1);
  const reloaded = await open(engine, "i-assess-lost", "alder", "lead");
  assert.match(reloaded.ui.text(), /With planner since /);
  assert.equal(writesTo(engine, "/assess"), 1, "a reload writes nothing");
  assert.equal(
    await eventCount(engine, "i-assess-lost", "assess", "alder"),
    1,
    "a reload appends nothing",
  );
});

void test("a delayed item read holds the view on its pending write until it answers, then shows the saved item", async () => {
  const engine = planningEngine();
  engine.seed("nucleus", papercut({ id: "i-park-slow", title: "Park with a slow read" }), {
    actor: "planner",
    atMs: now - HOUR,
  });
  const held: { release?: () => void } = {};
  let delaying = false;
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    const method = init?.method ?? "GET";
    const response = await engine.fetcher(input, init);
    if (method !== "GET" || !delaying || !path.endsWith("/history/item/i-park-slow"))
      return response;
    return new Promise<Response>((resolve) => {
      held.release = () => resolve(response);
    });
  };
  const { ui } = await open(engine, "i-park-slow", "nucleus", "papercut", { fetcher });
  delaying = true;
  ui.press("Park papercut");
  await waitFor(() => Boolean(ui.query("Park reason")), 2000, "park form");
  ui.type("Park reason", "Slow read.");
  ui.press("Park");
  await waitFor(() => typeof held.release === "function", 4000, "the read is held");
  assert.equal(writesTo(engine, "/park"), 1);
  assert.equal(ui.query("Park"), undefined, "no park control while the write settles");
  delaying = false;
  held.release!();
  await waitFor(() => state(ui) === "State: Parked", 4000, "parked once the read answers");
  assert.equal(writesTo(engine, "/park"), 1);
  assert.equal(await eventCount(engine, "i-park-slow", "park"), 1);
});

void test("an engine refusal leaves the form open with the reason and writes nothing", async () => {
  const engine = planningEngine();
  engine.seed("nucleus", papercut({ id: "i-refused", title: "Refused park" }), {
    actor: "planner",
    atMs: now - HOUR,
  });
  const { ui } = await open(engine, "i-refused", "nucleus", "papercut");
  // Another writer drops the item after the view opened it.
  await engine.fetcher("/api/engine/planning/nucleus/items/i-refused/drop", {
    method: "POST",
    body: JSON.stringify({ version: 1, disposition: "completed", reason: "Done elsewhere." }),
  });
  ui.press("Park papercut");
  await waitFor(() => Boolean(ui.query("Park reason")), 2000, "park form");
  ui.type("Park reason", "Too late.");
  ui.press("Park");
  await waitFor(() => /conflict/i.test(ui.text()), 4000, "refusal shown");
  assert.equal(ui.query("Retry refresh"), undefined, "a refusal is not a pending read");
  assert.ok(ui.query("Park reason"), "the form stays open with the reason");
  assert.equal(await eventCount(engine, "i-refused", "park"), 0);
});

void test("an unconfirmed park response with a lost item read offers only a read; the engine's park is kept and not sent again", async () => {
  const engine = planningEngine();
  engine.seed("nucleus", papercut({ id: "i-unconfirmed", title: "Unconfirmed park" }), {
    actor: "planner",
    atMs: now - HOUR,
  });
  // The park's response is lost and the item reads that follow fail until the test restores them.
  const lost = { response: false, reads: false };
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    const method = init?.method ?? "GET";
    if (
      method === "GET" &&
      lost.reads &&
      (path.endsWith("/planning/nucleus/items/i-unconfirmed") ||
        path.endsWith("/history/item/i-unconfirmed"))
    )
      return new Response("unavailable", { status: 503 });
    const response = await engine.fetcher(input, init);
    if (!lost.response && method === "POST" && path.endsWith("/items/i-unconfirmed/park")) {
      lost.response = true;
      lost.reads = true;
      throw new TypeError("Failed to fetch");
    }
    return response;
  };
  const { ui } = await open(engine, "i-unconfirmed", "nucleus", "papercut", { fetcher });
  ui.press("Park papercut");
  await waitFor(() => Boolean(ui.query("Park reason")), 2000, "park form");
  ui.type("Park reason", "The response is lost.");
  ui.press("Park");
  await waitFor(
    () => Boolean(ui.query("Retry refresh")),
    4000,
    "unconfirmed write with a lost read offers a retry",
  );
  assert.match(ui.text(), /did not confirm the change/);
  assert.equal(ui.query("Park reason"), undefined, "no park form is offered before the read");
  assert.equal(writesTo(engine, "/park"), 1);
  assert.equal(await eventCount(engine, "i-unconfirmed", "park"), 1, "the engine applied the park");
  lost.reads = false;
  ui.press("Retry refresh");
  await waitFor(() => state(ui) === "State: Parked", 4000, "read shows the saved park");
  assert.match(ui.text(), /did not confirm the change/, "the note survives the read");
  assert.equal(writesTo(engine, "/park"), 1, "the park was not sent again");
  assert.equal(await eventCount(engine, "i-unconfirmed", "park"), 1);
});

void test("an unconfirmed park response with a readable item shows the saved state at once", async () => {
  const engine = planningEngine();
  engine.seed("nucleus", papercut({ id: "i-readable", title: "Readable after loss" }), {
    actor: "planner",
    atMs: now - HOUR,
  });
  let lostOnce = false;
  const fetcher: typeof fetch = async (input, init) => {
    const response = await engine.fetcher(input, init);
    if (!lostOnce && init?.method === "POST" && String(input).endsWith("/items/i-readable/park")) {
      lostOnce = true;
      throw new TypeError("Failed to fetch");
    }
    return response;
  };
  const { ui } = await open(engine, "i-readable", "nucleus", "papercut", { fetcher });
  ui.press("Park papercut");
  await waitFor(() => Boolean(ui.query("Park reason")), 2000, "park form");
  ui.type("Park reason", "The response is lost.");
  ui.press("Park");
  await waitFor(() => state(ui) === "State: Parked", 4000, "the read shows the saved park");
  assert.match(ui.text(), /did not confirm the change/);
  assert.equal(ui.query("Retry refresh"), undefined);
  assert.equal(writesTo(engine, "/park"), 1);
  assert.equal(await eventCount(engine, "i-readable", "park"), 1);
});

/** An edit whose response is lost: the engine applies it when `applied` is true, and the response never arrives. */
function editResponseLost(engine: ReturnType<typeof planningEngine>, id: string, applied: boolean) {
  let lost = false;
  return async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input);
    if (!lost && init?.method === "PUT" && path.endsWith(`/items/${id}`)) {
      lost = true;
      if (applied) await engine.fetcher(input, init);
      throw new TypeError("Failed to fetch");
    }
    return engine.fetcher(input, init);
  };
}

void test("an unconfirmed edit that the engine applied closes the draft and shows the stored text", async () => {
  const engine = planningEngine();
  engine.seed("alder", lead({ id: "i-edit-applied", title: "Before" }), {
    actor: "planner",
    atMs: now - DAY,
  });
  const { ui } = await open(engine, "i-edit-applied", "alder", "lead", {
    fetcher: editResponseLost(engine, "i-edit-applied", true),
  });
  ui.press("Edit lead");
  await waitFor(() => Boolean(ui.query("Title")), 2000, "editor");
  ui.type("Title", "Applied edit");
  ui.press("Save changes");
  await waitFor(
    () => /did not confirm the change/.test(ui.text()) && state(ui) === "State: Open",
    4000,
    "read shows the applied edit",
  );
  assert.equal(ui.query("Title"), undefined, "the draft is closed");
  assert.equal(ui.query("Save changes"), undefined, "no save is offered over the stored text");
  assert.match(ui.text(), /Applied edit/);
  assert.equal(writesTo(engine, "/items/i-edit-applied"), 1);
  assert.equal(await eventCount(engine, "i-edit-applied", "edit", "alder"), 1);
});

void test("an unconfirmed edit the engine did not apply keeps the draft beside the stored version, and nothing is sent again", async () => {
  const engine = planningEngine();
  engine.seed("alder", lead({ id: "i-edit-unapplied", title: "Before" }), {
    actor: "planner",
    atMs: now - DAY,
  });
  const { ui } = await open(engine, "i-edit-unapplied", "alder", "lead", {
    fetcher: editResponseLost(engine, "i-edit-unapplied", false),
  });
  ui.press("Edit lead");
  await waitFor(() => Boolean(ui.query("Title")), 2000, "editor");
  ui.type("Title", "Unapplied edit");
  ui.press("Save changes");
  await waitFor(
    () => /did not confirm the edit/.test(ui.text()),
    4000,
    "draft kept with the compare",
  );
  assert.ok(ui.query("Title"), "the draft is still open");
  assert.ok(ui.query("Saved version"), "the stored version is shown beside the draft");
  assert.equal(engine.item("alder", "i-edit-unapplied").title, "Before");
  assert.equal(
    writesTo(engine, "/items/i-edit-unapplied"),
    0,
    "the lost write never reached the engine",
  );
  assert.equal(await eventCount(engine, "i-edit-unapplied", "edit", "alder"), 0);
});

void test("an unconfirmed applied edit with a lost read closes the draft once the retry reads the item", async () => {
  const engine = planningEngine();
  engine.seed("alder", lead({ id: "i-edit-retry", title: "Before" }), {
    actor: "planner",
    atMs: now - DAY,
  });
  const lost = readsLostAfter(engine, "i-edit-retry", "");
  let lostWrite = false;
  // The engine applies the edit and the response is lost; the reads that follow answer 503 until the retry.
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    if (!lostWrite && init?.method === "PUT" && path.endsWith("/items/i-edit-retry")) {
      lostWrite = true;
      lost.outage.down = true;
      await engine.fetcher(input, init);
      throw new TypeError("Failed to fetch");
    }
    return lost.fetcher(input, init);
  };
  const { ui } = await open(engine, "i-edit-retry", "alder", "lead", { fetcher });
  ui.press("Edit lead");
  await waitFor(() => Boolean(ui.query("Title")), 2000, "editor");
  ui.type("Title", "Retried read");
  ui.press("Save changes");
  await waitFor(() => Boolean(ui.query("Retry refresh")), 4000, "retry offered");
  assert.match(ui.text(), /did not confirm the change/);
  assert.equal(writesTo(engine, "/items/i-edit-retry"), 1);
  lost.outage.down = false;
  ui.press("Retry refresh");
  await waitFor(
    () => /Retried read/.test(ui.text()) && !ui.query("Title"),
    4000,
    "the retry closes the draft",
  );
  assert.equal(ui.query("Save changes"), undefined);
  assert.equal(writesTo(engine, "/items/i-edit-retry"), 1, "the retry only reads");
  assert.equal(await eventCount(engine, "i-edit-retry", "edit", "alder"), 1);
});

void test("an unconfirmed unapplied edit with a lost read keeps the draft beside the saved version after retry", async () => {
  const engine = planningEngine();
  engine.seed("alder", lead({ id: "i-edit-retry-unapplied", title: "Before" }), {
    actor: "planner",
    atMs: now - DAY,
  });
  const lost = readsLostAfter(engine, "i-edit-retry-unapplied", "");
  let lostWrite = false;
  // The edit never reaches the engine; the reads that follow answer 503 until the retry.
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    if (!lostWrite && init?.method === "PUT" && path.endsWith("/items/i-edit-retry-unapplied")) {
      lostWrite = true;
      lost.outage.down = true;
      throw new TypeError("Failed to fetch");
    }
    return lost.fetcher(input, init);
  };
  const { ui } = await open(engine, "i-edit-retry-unapplied", "alder", "lead", { fetcher });
  ui.press("Edit lead");
  await waitFor(() => Boolean(ui.query("Title")), 2000, "editor");
  ui.type("Title", "Lost before engine");
  ui.press("Save changes");
  await waitFor(() => Boolean(ui.query("Retry refresh")), 4000, "retry offered");
  assert.match(ui.text(), /did not confirm the change/);
  lost.outage.down = false;
  ui.press("Retry refresh");
  await waitFor(
    () => /did not confirm the edit/.test(ui.text()) && Boolean(ui.query("Saved version")),
    4000,
    "the retry keeps draft beside saved version",
  );
  assert.ok(ui.query("Title"), "the draft stays open");
  assert.equal(ui.get("Title").props.value, "Lost before engine");
  assert.equal(writesTo(engine, "/items/i-edit-retry-unapplied"), 0);
  assert.equal(await eventCount(engine, "i-edit-retry-unapplied", "edit", "alder"), 0);
});

void test("park sends the version the form opened at; an edit made while it is open refuses the park and nothing is overwritten", async () => {
  const engine = planningEngine();
  engine.seed("nucleus", papercut({ id: "i-park-fence", title: "Park after another edit" }), {
    actor: "planner",
    atMs: now - HOUR,
  });
  const { ui } = await open(engine, "i-park-fence", "nucleus", "papercut");
  ui.press("Park papercut");
  await waitFor(() => Boolean(ui.query("Park reason")), 2000, "park form");
  await engine.fetcher("/api/engine/planning/nucleus/items/i-park-fence", {
    method: "PUT",
    body: JSON.stringify({ version: 1, title: "Edited elsewhere", body: "Newer text", lanes: [] }),
  });
  ui.type("Park reason", "Based on the text before the edit.");
  ui.type("Revisit on", "2099-01-15");
  ui.press("Park");
  await waitFor(() => /conflict/i.test(ui.text()), 4000, "stale park refused");
  const park = engine.writes.at(-1)!;
  assert.equal(park.path, "/planning/nucleus/items/i-park-fence/park");
  assert.equal(requestedVersion(park.body), 1);
  assert.equal(await eventCount(engine, "i-park-fence", "park"), 0);
  assert.ok(ui.query("Park reason"), "the form stays open with the reason");
});

void test("revisit sends the version shown when the date was first changed; a park made since refuses it", async () => {
  const engine = planningEngine();
  const parked = {
    ...papercut({ id: "i-revisit-fence", title: "Revisit after another park" }),
    state: "parked" as const,
    reason: "Wait for the release.",
    revisitAt: new Date(now - DAY).toISOString(),
  };
  engine.seed("nucleus", parked, { actor: "planner", atMs: now - 8 * DAY }, [
    { actor: "planner", atMs: now - 6 * DAY, action: "park", item: parked },
  ]);
  const { ui } = await open(engine, "i-revisit-fence", "nucleus", "papercut");
  ui.type("Revisit", "2099-03-01");
  await waitFor(() => Boolean(ui.query("Save revisit date")), 2000, "save offered");
  // The seeded history makes this item version 2, the version the view shows.
  await engine.fetcher("/api/engine/planning/nucleus/items/i-revisit-fence/park", {
    method: "POST",
    body: JSON.stringify({ reason: "Newer reason.", revisitAt: null, version: 2 }),
  });
  ui.press("Save revisit date");
  await waitFor(() => /conflict/i.test(ui.text()), 4000, "stale revisit refused");
  const save = engine.writes.at(-1)!;
  assert.equal(save.path, "/planning/nucleus/items/i-revisit-fence/park");
  assert.equal(requestedVersion(save.body), 2);
});
