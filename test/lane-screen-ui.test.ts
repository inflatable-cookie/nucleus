import type { BoardLead } from "../shared/schema/leads";
import type { LaneDocumentVersion, LaneView } from "../shared/schema/lanes";
import type { Project } from "../shared/schema/projects";
import { test } from "node:test";
import assert from "node:assert/strict";
import React, { useState } from "react";
import { mount, useNativeStubs, type HostNode } from "./support/render";
import { observeIntersections } from "./support/intersection";

import type {
  LaneDocumentRead,
  LaneDraft,
  LaneListRead,
} from "../client/lane-screen";

useNativeStubs();
const h = React.createElement;
const c = new Proxy({}, { get: () => "#000" }) as never;
const textOf = (node: HostNode | string): string =>
  typeof node === "string" ? node : node.children.map(textOf).join(" ");
const settle = () => new Promise((resolve) => setImmediate(resolve));

const lane = {
  key: "alpha-lane",
  title: "Alpha lane",
  aim: "Make planning readable",
  status: "active",
  note: "",
  repositories: [{ origin: "owner/alpha", path: "/alpha" }],
  liveByPhase: { working: 1 },
  terminalCount: 0,
  recentOutcomes: [],
  lastActivityAt: null,
} as unknown as LaneView;

const version = (number: number, text: string): LaneDocumentVersion =>
  ({
    key: "alpha-lane",
    version: number,
    text,
    digest: `sha256:${"0".repeat(64)}`,
    author: "operator (board)",
    createdAt: "2026-11-06T09:00:00Z",
  }) as LaneDocumentVersion;
const latest = version(
  3,
  "# Alpha\n\nThe aim, in brief.\n\n## Scope\n\nLine one.\nLine two.\nLine three.\nLine four.\nLine five.\nLine six.\nLine seven.\nLine eight.\nThe last line of the full text.",
);
const earlier = version(2, "# Alpha\n\nAn earlier wording.");

const lead = (
  id: string,
  title: string,
  tags: string[] = [],
  papercutArea: string | null = null,
): BoardLead =>
  ({
    id,
    title,
    preview: `${title} body`,
    lanes: ["alpha-lane"],
    tags,
    papercutArea,
    repositories: [],
    state: "open",
  }) as unknown as BoardLead;

type Over = {
  lane?: LaneView;
  compact?: boolean;
  canEdit?: boolean;
  busy?: boolean;
  doc?: LaneDocumentRead;
  draft?: LaneDraft | null;
  tasks?: { total?: number; error?: boolean; rows?: React.ReactNode };
  leads?: LaneListRead<BoardLead>;
  onSaveDocument?: (input: { version: number; text: string }) => Promise<void>;
  readVersion?: (version: number) => Promise<LaneDocumentVersion | null>;
};

async function mountLane(over: Over = {}) {
  const { LaneScreen, draftAfterSave } = await import("../client/lane-screen");
  const log = {
    saves: [] as Array<{ version: number; text: string }>,
    saved: [] as LaneDraft[],
    opened: [] as string[],
    drafts: [] as unknown[],
    reads: [] as number[],
    status: [] as string[],
  };
  const props: Over = { ...over };
  const projects: Project[] = [];
  function Harness() {
    const [draft, setDraft] = useState<LaneDraft | null>(props.draft ?? null);
    return h(LaneScreen, {
      lane: props.lane ?? lane,
      compact: props.compact ?? false,
      projects,
      plans: [],
      busy: props.busy ?? false,
      canEdit: props.canEdit ?? true,
      doc: props.doc ?? { data: latest },
      draft,
      onDraft: (next: LaneDraft | null) => {
        log.drafts.push(next);
        setDraft(next);
      },
      onSaveDocument:
        props.onSaveDocument ??
        (async (input: { version: number; text: string }) => {
          log.saves.push(input);
        }),
      onSaved: (saved: LaneDraft) => {
        log.saved.push(saved);
        setDraft((current) => draftAfterSave(current, saved));
      },
      onRetryDocument: () => {},
      readVersion:
        props.readVersion ??
        (async (number: number) => {
          log.reads.push(number);
          return number === 2 ? earlier : number === 3 ? latest : null;
        }),
      tasks: props.tasks ?? { total: 0 },
      leads: props.leads ?? { items: [] },
      onOpenLead: (item: BoardLead) => log.opened.push(`lead:${item.id}`),
      onRetryLeads: () => {},
      onSelectProject: () => {},
      onSetStatus: (status: string) => log.status.push(status),
      c,
    });
  }
  const ui = mount(h(Harness));
  return {
    ui,
    log,
    /** Replaces the props the screen is given, as a fresh read would. */
    set(next: Over) {
      Object.assign(props, next);
      ui.update(h(Harness));
    },
  };
}

test("the document states are distinct: loading, failed, none yet, and the document's name and version", async () => {
  const loading = await mountLane({ doc: {} });
  assert.match(loading.ui.text(), /Loading document…/);
  assert.equal(
    loading.ui.query("Read full document for Alpha lane"),
    undefined,
  );

  const failed = await mountLane({ doc: { error: "socket closed" } });
  assert.match(
    failed.ui.text(),
    /Couldn’t load the lane document: socket closed/,
  );
  assert.equal(
    failed.ui.get("Retry the Alpha lane document").props.accessibilityLabel,
    "Retry the Alpha lane document",
  );
  assert.doesNotMatch(failed.ui.text(), /No lane document yet/);

  const none = await mountLane({ doc: { data: null } });
  assert.match(none.ui.text(), /No lane document yet\./);
  assert.equal(
    none.ui.get("Write document for Alpha lane").props.accessibilityLabel,
    "Write document for Alpha lane",
  );

  const ready = await mountLane();
  const box = textOf(ready.ui.get("Lane document"));
  assert.match(
    box,
    /Document\s+Alpha\s+Version\s+3\s+· edited/,
    "the side column names the document by its first heading, with its version and age",
  );
  assert.doesNotMatch(ready.ui.text(), /# Alpha/, "no raw Markdown markers");
  assert.doesNotMatch(
    ready.ui.text(),
    /The last line of the full text/,
    "the full text waits for Open document",
  );
  assert.ok(ready.ui.get("Read full document for Alpha lane"));
  assert.ok(ready.ui.get("Edit the Alpha lane document"));
});

test("a stale document says which version it shows and that it may be out of date", async () => {
  const stale = await mountLane({ doc: { data: latest, error: "timeout" } });
  assert.match(
    stale.ui.text(),
    /Showing version 3\. The latest could not be refreshed: timeout\. It may be out of date\./,
  );
  assert.ok(stale.ui.get("Retry refreshing the Alpha lane document"));
  assert.ok(stale.ui.get("Lane document"), "the last read stays on screen");
});

test("unknown revision times do not produce an invalid displayed age", async () => {
  const { ui } = await mountLane({ doc: { data: { ...latest, createdAt: "" } }, readVersion: async () => ({ ...earlier, createdAt: "" }) });
  assert.match(textOf(ui.get("Lane document")), /Version\s+3/);
  assert.doesNotMatch(ui.text(), /edited|NaN/);
  ui.press("Read full document for Alpha lane");
  ui.press("Show the earlier version of Alpha lane");
  await settle();
  assert.match(ui.text(), /Version 2 · operator \(board\) · not the latest/);
  assert.doesNotMatch(ui.text(), /NaN|Invalid Date/);
});

test("reading the full document shows every line, and older versions are read on demand", async () => {
  const { ui, log } = await mountLane();
  ui.press("Read full document for Alpha lane");
  assert.ok(ui.get("Lane document, full text"));
  assert.match(ui.text(), /The last line of the full text\./);
  assert.ok(
    ui
      .ofType("Text")
      .some(
        (node) =>
          node.props.accessibilityRole === "header" &&
          node.children.join("") === "Alpha",
      ),
    "a Markdown heading is set as a heading",
  );

  ui.press("Show the earlier version of Alpha lane");
  await settle();
  assert.deepEqual(log.reads, [2]);
  assert.match(
    ui.text(),
    /Version 2 · operator \(board\) · .* · not the latest/,
  );
  assert.match(ui.text(), /An earlier wording\./);

  ui.press("Show the latest version of Alpha lane");
  assert.match(ui.text(), /The last line of the full text\./);

  ui.press("Back to lane Alpha lane");
  assert.ok(ui.get("Lane document"));
  assert.equal(ui.query("Lane document, full text"), undefined);
});

test("saving sends the version the text was written against and clears the draft on success", async () => {
  const { ui, log } = await mountLane();
  ui.press("Edit the Alpha lane document");
  assert.ok(ui.get("Lane document editor"));
  assert.match(ui.text(), /Editing Alpha lane from version 3/);
  ui.type("Lane document text", "# Alpha\n\nRevised.");
  assert.equal(ui.get("Save the Alpha lane document").props.disabled, false);
  ui.press("Save the Alpha lane document");
  await settle();
  assert.deepEqual(log.saves, [{ version: 3, text: "# Alpha\n\nRevised." }]);
  assert.equal(
    ui.query("Lane document editor"),
    undefined,
    "the editor closes once the save lands",
  );
  assert.equal(log.saved.length, 1, "the completion reports the draft it saved");
  assert.equal(log.saved[0].base, 3);
  assert.equal(log.saved[0].text, "# Alpha\n\nRevised.");
});

test("a refused save reports no completion, so its draft is not cleared", async () => {
  const { ui, log } = await mountLane({
    onSaveDocument: async () => {
      throw new Error("Lane document alpha-lane changed to version 4");
    },
  });
  ui.press("Edit the Alpha lane document");
  ui.type("Lane document text", "Mine.");
  ui.press("Save the Alpha lane document");
  await settle();
  assert.equal(log.saved.length, 0);
  assert.equal(ui.get("Lane document text").props.value, "Mine.");
});

test("a save completion clears only the draft it submitted, so a newer draft survives", async () => {
  const { draftAfterSave } = await import("../client/lane-screen");
  const submitted: LaneDraft = { base: 3, text: "Mine.", start: latest.text };
  const newer: LaneDraft = { ...submitted, text: "Mine, again." };
  const other: LaneDraft = { base: 3, text: "Other lane.", start: latest.text };
  assert.equal(draftAfterSave(submitted, submitted), null);
  assert.equal(draftAfterSave(newer, submitted), newer);
  assert.equal(draftAfterSave(other, submitted), other);
  assert.equal(draftAfterSave(null, submitted), null);
});

test("a save with no change is refused, and a refused save keeps the operator's text", async () => {
  const refused = await mountLane({
    onSaveDocument: async () => {
      throw new Error(
        "Lane document alpha-lane changed to version 4; reload before saving",
      );
    },
  });
  refused.ui.press("Edit the Alpha lane document");
  assert.equal(
    refused.ui.get("Save the Alpha lane document").props.disabled,
    true,
    "no change, nothing to save",
  );
  assert.match(refused.ui.text(), /No changes to save\./);

  refused.ui.type("Lane document text", "Mine.");
  refused.ui.press("Save the Alpha lane document");
  await settle();
  assert.match(
    refused.ui.text(),
    /Not saved: Lane document alpha-lane changed to version 4; reload before saving\. Your text is kept\./,
  );
  assert.equal(refused.ui.get("Lane document text").props.value, "Mine.");
});

test("a document that changed under a draft blocks saving until the operator picks the new base", async () => {
  const { ui, log, set } = await mountLane({
    draft: { base: 3, text: "Mine.", start: latest.text },
  });
  assert.ok(ui.get("Lane document editor"), "a kept draft opens the editor");
  assert.equal(ui.query("Lane document changed"), undefined);

  set({ doc: { data: version(4, "Newer text from another operator.") } });
  const alert = ui.get("Lane document changed");
  assert.equal(alert.props.accessibilityRole, "alert");
  assert.match(
    ui.text(),
    /The document changed to version 4 while you were editing/,
  );
  assert.equal(
    ui.get("Save the Alpha lane document").props.disabled,
    true,
    "saving over newer text is refused",
  );
  assert.equal(
    ui.get("Lane document text").props.value,
    "Mine.",
    "the text is kept",
  );

  ui.press("Use version 4 of Alpha lane as the base for my text");
  assert.equal(ui.get("Save the Alpha lane document").props.disabled, false);
  ui.press("Save the Alpha lane document");
  await settle();
  assert.deepEqual(log.saves, [{ version: 4, text: "Mine." }]);
});

test("discarding a conflicting draft drops the text and keeps the latest version", async () => {
  const { ui, log, set } = await mountLane({
    draft: { base: 3, text: "Mine.", start: latest.text },
  });
  set({ doc: { data: version(4, "Newer.") } });
  ui.press("Discard my text for Alpha lane and keep the latest");
  assert.equal(ui.query("Lane document editor"), undefined);
  assert.equal(log.drafts.at(-1), null);
  assert.doesNotMatch(ui.text(), /Mine\./);
  assert.ok(
    ui.get("Lane document"),
    "the latest version is what the lane shows",
  );
});

test("the first version is written from version zero, with no latest text to compare", async () => {
  const { ui, log } = await mountLane({ doc: { data: null } });
  ui.press("Write document for Alpha lane");
  assert.match(ui.text(), /Write the first version of Alpha lane/);
  ui.type("Lane document text", "First.");
  ui.press("Save the Alpha lane document");
  await settle();
  assert.deepEqual(log.saves, [{ version: 0, text: "First." }]);
});

test("a draft from before the tab was left opens in the editor, and Edit never replaces it", async () => {
  const { ui, log } = await mountLane({
    draft: { base: 3, text: "Kept.", start: latest.text },
  });
  assert.equal(ui.get("Lane document text").props.value, "Kept.");
  ui.press("Cancel changes to the Alpha lane document");
  assert.equal(log.drafts.at(-1), null);
  ui.press("Edit the Alpha lane document");
  assert.equal(
    ui.get("Lane document text").props.value,
    latest.text,
    "a fresh edit starts from the latest text",
  );
});

test("engine work loading, failure and empty states remain distinct", async () => {
  const { RustListRows } = await import("../client/board/inbox-list");
  let retried = false;
  const rust = {
    tasks: undefined,
    error: null,
    retry: () => { retried = true; },
    selected: null,
    onSelect: () => {},
    project: () => ({ name: "Alpha", badge: null }),
  };
  const loading = await mountLane({
    tasks: { rows: h(RustListRows, { c, view: "working", rust }) },
  });
  assert.match(loading.ui.text(), /Loading engine tasks…/);
  assert.doesNotMatch(loading.ui.text(), /No tasks running in this lane|1 task/);

  const failed = await mountLane({
    tasks: {
      total: 0,
      error: true,
      rows: h(RustListRows, { c, view: "working", rust: { ...rust, tasks: [], error: new Error("timeout") } }),
    },
  });
  assert.doesNotMatch(failed.ui.text(), /No tasks running in this lane/);
  failed.ui.press("Retry loading engine tasks");
  assert.equal(retried, true);

  const empty = await mountLane({
    lane: { ...lane, liveByPhase: {}, terminalCount: 0 } as LaneView,
    tasks: { total: 0, rows: h(RustListRows, { c, view: "working", rust: { ...rust, tasks: [] } }) },
  });
  assert.match(empty.ui.text(), /No tasks running in this lane/);
  assert.match(empty.ui.text(), /0\s*in total/);
  assert.match(empty.ui.text(), /Nothing finished yet\./);
});

test("leads and papercuts split the lane's open records, and each opens its record", async () => {
  const records = [
    lead("l1", "Triage the plan"),
    lead("p1", "Board overflow", ["papercut"], "board"),
    lead("l2", "Second lead"),
  ];
  const { ui, log } = await mountLane({ leads: { items: records } });
  assert.ok(ui.get("Leads waiting: 2"));
  assert.ok(ui.get("Papercuts waiting: 1"));
  assert.ok(ui.get("Open lead Triage the plan"));
  assert.equal(
    ui.query("Open lead Board overflow"),
    undefined,
    "a papercut is not listed as a lead",
  );
  ui.press("Open lead Triage the plan");
  assert.deepEqual(log.opened, ["lead:l1"]);

  assert.ok(ui.get("Open papercut Board overflow"));
  assert.match(
    textOf(ui.get("Waiting to start")),
    /Triage the plan[\s\S]*Board overflow/,
    "both wait to start, leads first",
  );
  ui.press("Open papercut Board overflow");
  assert.deepEqual(log.opened, ["lead:l1", "lead:p1"]);
});

test("lead lists page eight at a time from the complete read, so a first page is never a total", async () => {
  const records = Array.from({ length: 10 }, (_, index) =>
    lead(`l${index}`, `Lead ${index}`),
  );
  const { ui } = await mountLane({ leads: { items: records } });
  assert.ok(
    ui.get("Leads waiting: 10"),
    "the count is the lane's total, not the page",
  );
  assert.match(ui.text(), /Showing 8 of 10 leads\./);
  assert.ok(ui.get("Open lead Lead 7"));
  assert.equal(
    ui.query("Open lead Lead 8"),
    undefined,
    "the rest wait for the next page",
  );
  ui.press("Show 2 more leads");
  assert.ok(ui.get("Open lead Lead 9"));
  assert.doesNotMatch(
    ui.text(),
    /Showing 8 of 10 leads/,
    "every lead shown ends the paging line",
  );
  assert.equal(ui.query("Show 2 more leads"), undefined);

  const cuts = Array.from({ length: 9 }, (_, index) =>
    lead(`p${index}`, `Papercut ${index}`, ["papercut"], "board"),
  );
  const paged = await mountLane({ leads: { items: cuts } });
  assert.ok(paged.ui.get("Papercuts waiting: 9"));
  assert.match(paged.ui.text(), /Showing 8 of 9 papercuts\./);
  paged.ui.press("Show 1 more papercuts");
  assert.ok(paged.ui.get("Open papercut Papercut 8"));
});

test("a lane's lead list loads its next page when its end comes into view, without a click (nucleus#1608)", async (t) => {
  const io = observeIntersections(t);
  const records = Array.from({ length: 10 }, (_, index) =>
    lead(`l${index}`, `Lead ${index}`),
  );
  const { ui } = await mountLane({ leads: { items: records } });
  assert.equal(ui.query("Open lead Lead 8"), undefined);
  io.enter(ui.query("Show 2 more leads"));
  assert.ok(ui.get("Open lead Lead 9"), "the next page arrives on approach");
  assert.equal(ui.query("Show 2 more leads"), undefined);
});

test("a lead list still loading or failing shows no count, so a partial read is never a total", async () => {
  const loading = await mountLane({ leads: {} });
  assert.match(loading.ui.text(), /Loading leads…/);
  assert.ok(loading.ui.get("Leads waiting: …"), "no count while loading");

  const failed = await mountLane({ leads: { error: "lead.board refused" } });
  assert.match(failed.ui.text(), /Couldn’t load leads: lead\.board refused/);
  assert.match(failed.ui.text(), /Nothing here is a total until it loads\./);
  assert.ok(failed.ui.get("Leads waiting: …"), "no count from a failed read");
  assert.ok(failed.ui.get("Retry loading leads"));

  const stale = await mountLane({
    leads: { items: [lead("l1", "Kept")], error: "timeout" },
  });
  assert.match(
    stale.ui.text(),
    /Showing the last leads read\. It may be out of date: timeout/,
  );
  assert.ok(stale.ui.get("Leads waiting: 1"));
});

test("nothing waiting says so once, with no empty tabs", async () => {
  const { ui } = await mountLane({ leads: { items: [] } });
  assert.match(textOf(ui.get("Waiting to start")), /Nothing waiting/);
  assert.equal(ui.query(/^Show (leads|papercuts) for /), undefined, "no tabs");
});

test("the header names the horizon, open state and other plans; Mark done asks first, Reopen returns it, and Edit lane keeps its action", async () => {
  const projects = [
    {
      key: "alpha",
      name: "Alpha project",
      repositories: [{ origin: "owner/alpha", path: "/alpha" }],
      primary: { origin: "owner/alpha", path: "/alpha" },
    },
    {
      key: "beta",
      name: "Beta project",
      repositories: [{ origin: "owner/alpha", path: "/alpha" }],
      primary: { origin: "owner/alpha", path: "/alpha" },
    },
  ] as unknown as Project[];
  const plan = (project: string, horizon: "now" | "later", note: string) => ({
    project,
    version: 2,
    author: "the planner",
    createdAt: new Date().toISOString(),
    entries: [
      {
        lane: "alpha-lane",
        horizon,
        note,
        doneWhen: "The plan reads plainly.",
      },
    ],
  });
  const { LaneScreen } = await import("../client/lane-screen");
  const status: string[] = [];
  const ui = mount(
    h(LaneScreen, {
      lane: {
        ...lane,
        keep: {
          reason: "One more pass on the copy.",
          at: "2026-11-20T00:00:00Z",
          by: "operator",
        },
      } as LaneView,
      project: "alpha",
      compact: false,
      projects,
      plans: [
        plan("alpha", "now", "Copy pass in review."),
        plan("beta", "later", ""),
      ] as never,
      busy: false,
      canEdit: true,
      doc: { data: latest },
      draft: null,
      onDraft: (next: unknown) => status.push(next ? "draft" : "no draft"),
      onSaveDocument: async () => {},
      onSaved: () => {},
      onRetryDocument: () => {},
      readVersion: async () => null,
      tasks: { total: 0 },
      leads: { items: [] },
      onOpenLead: () => {},
      onSetStatus: (next: string) => status.push(next),
      onSelectProject: (key: string) => status.push(`show:${key}`),
      c,
    }),
  );
  assert.match(ui.text(), /Now\s*Open\s*Also on Beta project \(Later\)/);
  assert.match(
    textOf(ui.get("Finish line")),
    /The plan reads plainly\.[\s\S]*Why it’s still open:[\s\S]*One more pass on the copy\./,
  );
  assert.match(
    textOf(ui.get("Latest status")),
    /Copy pass in review\.[\s\S]*the planner · just now/,
  );
  assert.ok(ui.get("Alpha project: Now"));
  ui.press("Show the Beta project plan, Later");
  assert.doesNotMatch(ui.text(), /step \d+ of|Shared by/);
  ui.press("Mark done Alpha lane");
  assert.ok(
    ui.get("Mark Alpha lane done"),
    "marking done asks first",
  );
  assert.match(
    ui.text(),
    /It moves to Finished lanes on every plan that lists it\. You can reopen it\./,
  );
  assert.match(ui.text(), /Alpha project \(Now\).*Beta project \(Later\)/);
  assert.match(ui.text(), /1 live task/);
  assert.deepEqual(
    status,
    ["show:beta"],
    "the confirmation writes nothing until it is confirmed",
  );
  ui.press("Cancel marking Alpha lane done");
  assert.equal(
    ui.query("Mark Alpha lane done"),
    undefined,
    "cancel closes the confirmation",
  );
  assert.deepEqual(status, ["show:beta"], "cancel writes nothing");
  ui.press("Mark done Alpha lane");
  ui.type("Closing note", "Landed.");
  ui.press("Mark Alpha lane done");
  assert.deepEqual(status, ["show:beta", "done"]);
  ui.press("Edit the Alpha lane document");
  assert.equal(status.at(-1), "draft", "Edit lane starts a document draft");
  const closedStatus: string[] = [];
  const closed = mount(
    h(LaneScreen, {
      lane: { ...lane, status: "done" } as LaneView,
      compact: false,
      projects: [],
      plans: [],
      busy: false,
      canEdit: true,
      doc: { data: latest },
      draft: null,
      onDraft: () => {},
      onSaveDocument: async () => {},
      onSaved: () => {},
      onRetryDocument: () => {},
      readVersion: async () => null,
      tasks: { total: 0 },
      leads: { items: [] },
      onOpenLead: () => {},
      onSetStatus: (next: string) => closedStatus.push(next),
      c,
    }),
  );
  assert.ok(closed.get("Lane closed"));
  assert.equal(
    closed.query("Mark done Alpha lane"),
    undefined,
    "a closed lane has nothing to mark done",
  );
  assert.doesNotMatch(closed.text(), /Close lane/, "no Close lane control remains");
  closed.press("Reopen lane Alpha lane help");
  assert.match(
    closed.text(),
    /Returns the lane to its saved plan position/,
    "the Reopen explanation lives in a help popover, not inline text",
  );
  closed.press("Reopen lane Alpha lane");
  assert.deepEqual(closedStatus, ["active"], "reopen needs no confirmation");
  assert.match(textOf(closed.get("Finish line")), /Not set/);
});

test("the side column sits beside the sections at wide sizes and stacks below them at narrow ones", async () => {
  const wide = await mountLane({ compact: false });
  assert.equal(wide.ui.get("Lane sections").props.style.flexDirection, "row");
  const narrow = await mountLane({ compact: true });
  assert.equal(
    narrow.ui.get("Lane sections").props.style.flexDirection,
    "column",
  );
});

test("raw keys, repositories and lane status stay behind Details", async () => {
  const { ui, log } = await mountLane();
  assert.equal(ui.query("Lane repositories"), undefined);
  assert.doesNotMatch(ui.text(), /alpha-lane/);
  ui.press("Show details for Alpha lane");
  assert.ok(ui.get("Lane repositories"));
  assert.match(ui.text(), /owner\/alpha \(\/alpha\)/);
  assert.match(ui.text(), /Key · alpha-lane/);
  assert.equal(ui.query("Set lane alpha-lane paused"), undefined);
  ui.press("Set lane alpha-lane abandoned");
  ui.type("Closing note", "Superseded by the release lane.");
  ui.press("Abandon Alpha lane");
  assert.deepEqual(log.status, ["abandoned"]);
});

test("the editor and reader are reachable only with a document the operator can write", async () => {
  const { ui } = await mountLane({ canEdit: false });
  assert.equal(ui.query("Edit the Alpha lane document"), undefined);
  assert.ok(ui.get("Read full document for Alpha lane"));
  const none = await mountLane({ canEdit: false, doc: { data: null } });
  assert.equal(none.ui.query("Write document for Alpha lane"), undefined);
});

test("a lane with no document yet and a read still loading keep Edit unavailable", async () => {
  const { ui } = await mountLane({ doc: {} });
  assert.equal(ui.query("Edit the Alpha lane document"), undefined);
  assert.equal(ui.query("Write document for Alpha lane"), undefined);
});
