import type { Lead } from "../shared/schema/leads";
import type { Project } from "../shared/schema/projects";
import type { PlanningTask } from "../shared/planning-tab";
import { test } from "node:test";
import { recentProjectActivity } from "./support/project-activity";
import assert from "node:assert/strict";
import React from "react";
import { mount, required, useNativeStubs } from "./support/render";
import { planningLaneLeads, type ProjectScope } from "../shared/project-scope";

useNativeStubs();
const load = () => import("../client/project-scope-controls");
const h = React.createElement;
const c = new Proxy({}, { get: () => "#000" }) as never;
const repo = (name: string) => ({ origin: `owner/${name}`, path: `/${name}` });
const project = (key: string, ...repos: ReturnType<typeof repo>[]): Project =>
  ({
    key,
    name: key,
    repositories: repos,
    primary: repos[0],
    owner: {
      agentId: "thread",
      assignedBy: "operator",
      assignedAt: "2026-10-03T00:00:00.000Z",
      note: "",
    },
  }) as Project;
const projects: [Project, Project, Project] = [
  project("consumer-b-v2", repo("consumer")),
  project("project-a-accelerator", repo("project-a")),
  project("other", repo("other")),
];
const memory = () => {
  const items = new Map<string, string>();
  return {
    getItem: (key: string) => items.get(key) ?? null,
    setItem: (key: string, value: string) => void items.set(key, value),
  };
};

test("1421 rendered: a plain click replaces the selection, Shift-click toggles one project", async () => {
  const { ProjectSelector, useProjectScope } = await load();
  const storage = memory();
  let seen: ProjectScope | null = null;
  function Harness() {
    const [scope, setScope] = useProjectScope(() => storage);
    seen = scope;
    return h(
      React.Fragment,
      null,
      h(ProjectSelector, {
        projects,
        tasks: [],
        leads: [],
        value: scope.projects,
        onChange: (keys) => setScope({ projects: keys }),
        onOpenChange: () => {},
        compact: false,
        c,
      }),
    );
  }
  const ui = mount(h(Harness));
  assert.equal(ui.get(/^Projects, /).props.accessibilityLabel, "Projects, All projects");
  assert.equal(ui.query("Project selector"), undefined, "closed until pressed");
  ui.press(/^Projects, /);
  assert.ok(ui.get("Project selector"));
  assert.equal(ui.ofType("Modal").length, 0, "a popover at the wide size");
  assert.equal(
    ui.get(/^Project consumer-b-v2/).props.accessibilityLabel,
    "Project consumer-b-v2, 0 active, 0 in total",
    "the zero total is included in the accessible project name",
  );
  // A plain click from empty selects one project and closes the picker.
  ui.press(/^Project consumer-b-v2/);
  assert.deepEqual(seen!.projects, ["consumer-b-v2"]);
  assert.equal(ui.query("Project selector"), undefined, "a plain click closes the picker");
  // A plain click from a single selection replaces it.
  ui.press(/^Projects, /);
  ui.press(/^Project project-a-accelerator/);
  assert.deepEqual(seen!.projects, ["project-a-accelerator"]);
  assert.equal(ui.query("Project selector"), undefined);
  assert.equal(ui.get(/^Projects, /).props.accessibilityLabel, "Projects, project-a-accelerator");
  // Clicking the sole selected project keeps it selected.
  ui.press(/^Projects, /);
  ui.press(/^Project project-a-accelerator/);
  assert.deepEqual(seen!.projects, ["project-a-accelerator"]);
  assert.equal(ui.query("Project selector"), undefined);
  // Shift-click adds one project and keeps the picker open (the React Native
  // event shape, with the DOM event under nativeEvent).
  ui.press(/^Projects, /);
  ui.press(/^Project consumer-b-v2/, { nativeEvent: { shiftKey: true } });
  assert.deepEqual(seen!.projects, ["project-a-accelerator", "consumer-b-v2"]);
  assert.ok(ui.get("Project selector"), "the picker stays open for a sequence of Shift-clicks");
  assert.equal(ui.get(/^Project consumer-b-v2/).props.accessibilityState.checked, true);
  assert.equal(ui.get(/^Project other/).props.accessibilityState.checked, false);
  assert.equal(ui.get(/^Projects, /).props.accessibilityLabel, "Projects, 2 projects");
  // Shift-click with the React Native Web top-level shape removes one project.
  ui.press(/^Project project-a-accelerator/, { shiftKey: true });
  assert.deepEqual(seen!.projects, ["consumer-b-v2"]);
  assert.ok(ui.get("Project selector"));
  // Shift-click removes the last one: empty means all projects.
  ui.press(/^Project consumer-b-v2/, { nativeEvent: { shiftKey: true } });
  assert.deepEqual(seen!.projects, []);
  assert.equal(
    ui.get(/^Projects, /).props.accessibilityLabel,
    "Projects, All projects",
    "none means all",
  );
  assert.ok(ui.get("Project selector"), "Shift-click never closes the picker");
});

test("1421 bundled: the Shift modifier survives the real client bundle (RN Web event path)", async () => {
  const { build } = await import("esbuild");
  const { createRequire } = await import("node:module");
  const { boardShellPlugin } = await import("./support/render");
  const built = await build({
    entryPoints: [new URL("../client/project-scope-controls.tsx", import.meta.url).pathname],
    bundle: true,
    plugins: [boardShellPlugin],
    platform: "node",
    format: "cjs",
    packages: "external",
    write: false,
  });
  const bytes = required(built.outputFiles[0], "the built bundle").text;
  // The bundled handler reads the modifier from the press event itself, so it
  // survives whatever React Native Web wraps the event in.
  assert.match(bytes, /shiftKey/, "the bundled selector reads the Shift modifier");
  const mod = { exports: {} as Record<string, unknown> };
  new Function("require", "module", "exports", bytes)(
    createRequire(import.meta.url),
    mod,
    mod.exports,
  );
  const BundledSelector = (mod.exports as { ProjectSelector: unknown })
    .ProjectSelector as typeof import("../client/project-scope-controls").ProjectSelector;
  const seen: string[][] = [];
  function Harness() {
    const [value, setValue] = React.useState<string[]>([]);
    return h(BundledSelector, {
      projects,
      tasks: [],
      leads: [],
      value,
      onChange: (keys) => {
        seen.push(keys);
        setValue(keys);
      },
      onOpenChange: () => {},
      compact: false,
      c,
    });
  }
  const ui = mount(h(Harness));
  ui.press(/^Projects, /);
  ui.press(/^Project consumer-b-v2/, { shiftKey: true });
  assert.deepEqual(seen, [["consumer-b-v2"]], "a top-level Shift press toggles through the bundle");
  assert.ok(ui.get("Project selector"), "the bundled picker stays open on Shift-click");
  ui.press(/^Project consumer-b-v2/);
  assert.deepEqual(seen.at(-1), ["consumer-b-v2"], "a plain press through the bundle selects one");
  assert.equal(
    ui.query("Project selector"),
    undefined,
    "a plain press through the bundle closes the picker",
  );
});

test("026-14b rendered: single-select, Clear back to all, and one top row of search and icons", async () => {
  const { ProjectSelector, useProjectScope } = await load();
  const storage = memory();
  let seen: ProjectScope | null = null;
  function Harness() {
    const [scope, setScope] = useProjectScope(() => storage);
    seen = scope;
    return h(
      React.Fragment,
      null,
      h(ProjectSelector, {
        projects,
        tasks: [],
        leads: [],
        value: scope.projects,
        onChange: (keys) => setScope({ projects: keys }),
        onOpenChange: () => {},
        compact: false,
        c,
      }),
    );
  }
  const ui = mount(h(Harness));
  assert.equal(ui.get(/^Projects, /).props.accessibilityLabel, "Projects, All projects");
  assert.equal(ui.query("Project selector"), undefined, "closed until pressed");
  ui.press(/^Projects, /);
  assert.ok(ui.get("Project selector"));
  assert.equal(ui.ofType("Modal").length, 0, "a popover at the wide size");
  // The open picker's top row: the search and the two icon actions. The Enabled
  // switch, All and None and the selection-count row are gone (nucleus#1476).
  assert.equal(ui.query("Enabled"), undefined, "no Enabled switch");
  assert.equal(ui.query("Select all projects"), undefined, "no All button");
  assert.ok(ui.get("Filter projects"));
  assert.ok(ui.get("Clear project selection"), "Clear is an icon action");
  assert.doesNotMatch(ui.text(), /selected/, "no separate selection-count row");
  ui.press(/^Project consumer-b-v2/);
  assert.deepEqual(seen!.projects, ["consumer-b-v2"]);
  assert.equal(ui.get(/^Projects, /).props.accessibilityLabel, "Projects, consumer-b-v2");
  ui.press(/^Projects, /);
  ui.press(/^Project project-a-accelerator/, {
    nativeEvent: { shiftKey: true },
  });
  assert.deepEqual(seen!.projects, ["consumer-b-v2", "project-a-accelerator"]);
  assert.equal(ui.get(/^Project consumer-b-v2/).props.accessibilityState.checked, true);
  assert.equal(ui.get(/^Project other/).props.accessibilityState.checked, false);
  assert.equal(ui.get(/^Projects, /).props.accessibilityLabel, "Projects, 2 projects");

  ui.type("Filter projects", "project-a");
  assert.deepEqual(
    ui
      .all(/^Project /)
      .filter((node) => node.props.accessibilityRole === "checkbox")
      .map((node) => node.props.accessibilityLabel),
    ["Project project-a-accelerator, 0 active, 0 in total"],
  );
  ui.type("Filter projects", "");
  // Clear empties the selection, so every project shows at once, and the picker stays open.
  ui.press("Clear project selection");
  assert.deepEqual(seen!.projects, []);
  assert.ok(ui.get("Project selector"), "Clear keeps the picker open");
  assert.equal(
    ui.all(/^Project /).filter((node) => node.props.accessibilityRole === "checkbox").length,
    3,
    "all projects show immediately",
  );
  assert.equal(
    ui.get(/^Projects, /).props.accessibilityLabel,
    "Projects, All projects",
    "none means all",
  );
  assert.equal(
    storage.getItem("nucleus:project-scope"),
    JSON.stringify({ projects: [] }),
    "only the selection is stored",
  );
});

test("026-14b rendered: the compact selector is a modal", async () => {
  const { ProjectSelector } = await load();
  const ui = mount(
    h(ProjectSelector, {
      projects,
      tasks: [],
      leads: [],
      value: [],
      onChange: () => {},
      onOpenChange: () => {},
      compact: true,
      c,
    }),
  );
  ui.press(/^Projects, /);
  assert.equal(ui.ofType("Modal").length, 1);
  assert.ok(ui.get("Project selector"));
  assert.ok(ui.get("Close project selector"));
  assert.ok(ui.get("Filter projects"), "the search sits in the modal");
  assert.ok(ui.get("Clear project selection"), "the compact modal carries the same icon action");
  ui.press("Close project selector");
  assert.equal(ui.query("Project selector"), undefined);
  assert.equal(ui.ofType("Modal").length, 0);
});

test("Spec 027 #11 retired 2026-11-22: the rendered selector has no Parked header or Unpark, and every project scopes", async () => {
  const { ProjectSelector } = await load();
  const all = [projects[0], projects[1], projects[2]];
  const chosen: string[][] = [];
  const ui = mount(
    h(ProjectSelector, {
      projects: all,
      tasks: [],
      leads: [],
      value: [],
      onChange: (keys) => chosen.push(keys),
      onOpenChange: () => {},
      compact: false,
      c,
    }),
  );
  ui.press(/^Projects, /);
  assert.equal(ui.query("Parked"), undefined, "parking is retired: no Parked group");
  assert.equal(ui.query("Unpark project-a-accelerator"), undefined, "no Unpark action anywhere");
  ui.press(/^Project project-a-accelerator/);
  assert.deepEqual(chosen, [["project-a-accelerator"]], "every project can be scoped");
  assert.doesNotMatch(
    ui.text(),
    /owner\/project-a|live tasks|open leads/,
    "rows carry the name only: no origin or count lines",
  );
  const { PlanningTab } = await import("../client/planning-panel");
  const planning = mount(
    h(PlanningTab, {
      sections: all.map((project) => ({ project })),
      projectActivity: recentProjectActivity(all),
      lanes: [],
      edits: {},
      selectedLane: "",
      step: "plan",
      compact: false,
      busy: false,
      lanePanel: null,
      onStep: () => {},
      onOpenLane: () => {},
      onEdit: () => {},
      onSave: () => {},
      onCancel: () => {},
      c,
    }),
  );
  assert.ok(
    planning.get("Project row project-a-accelerator"),
    "several projects show one compact row each",
  );
  assert.equal(planning.query("Plan for project-a-accelerator"), undefined);
  assert.equal(
    planning.query("Plan project project-a-accelerator"),
    undefined,
    "no selector in the tab",
  );
  planning.press("Project row project-a-accelerator");
  assert.ok(planning.get("Plan for project-a-accelerator"));
});

test("planning selection keeps the project with a lane across scope and partial reads", async () => {
  const { usePlanningLane } = await load();
  let api: ReturnType<typeof usePlanningLane> | null = null,
    left = 0;
  function Harness({
    scope,
    records,
  }: {
    scope: string[];
    records: Record<string, string[] | null>;
  }) {
    api = usePlanningLane(
      scope,
      (project, key) => records[project]?.includes(key) ?? null,
      () => {
        left++;
      },
    );
    return null;
  }
  const both = { a: ["shared"], b: ["shared"] };
  const ui = mount(h(Harness, { scope: ["a"], records: both }));
  api!.setLane("shared", "a");
  api!.setStep("lane");
  ui.update(h(Harness, { scope: ["b"], records: both }));
  assert.equal(api!.lane, "", "a namesake in the new scope does not retain the selection");
  assert.equal(api!.step, "plan");
  api!.setLane("shared", "a");
  api!.setStep("lane");
  ui.update(h(Harness, { scope: ["b"], records: { a: null, b: ["shared"] } }));
  assert.equal(api!.project, "a", "an incomplete read keeps a cross-scope search selection");
  ui.update(h(Harness, { scope: ["b"], records: { a: [], b: ["shared"] } }));
  assert.equal(
    api!.lane,
    "",
    "a complete missing record clears the selected project, even with a namesake",
  );
  assert.equal(left, 2);

  ui.update(h(Harness, { scope: ["a"], records: both }));
  api!.setLane("shared", "b");
  api!.setStep("lane");
  ui.update(h(Harness, { scope: ["b"], records: both }));
  assert.equal(api!.project, "b", "moving into the searched project keeps the lane");
  ui.update(h(Harness, { scope: ["a"], records: both }));
  assert.equal(api!.lane, "", "returning to the original scope closes the outside lane");
  assert.equal(api!.step, "plan");
  assert.equal(left, 3);
});

test("026-14a a lane shared by two projects shows only the selected projects' leads", () => {
  const both = [project("a", repo("a")), project("b", repo("b"))];
  const lead = (id: string, name: string, state = "open") =>
    ({
      id,
      state,
      lanes: ["shared"],
      repositories: [repo(name)],
    }) as unknown as Lead;
  const leads = [lead("from-a", "a"), lead("from-b", "b"), lead("closed-a", "a", "dropped")];
  assert.deepEqual(
    planningLaneLeads(leads, "shared", both, ["a"]).map((item) => item.id),
    ["from-a"],
  );
  assert.deepEqual(
    planningLaneLeads(leads, "shared", both, ["b"]).map((item) => item.id),
    ["from-b"],
  );
  assert.deepEqual(
    planningLaneLeads(leads, "shared", both, []).map((item) => item.id),
    ["from-a", "from-b"],
  );
});

test("026-14a/14b rendered Planning: two selected projects show both plans, none shows all, compact opens the lane in a modal over the plan", async () => {
  const { ProjectSelector, usePlanningLane, useProjectScope } = await load();
  const { PlanningTab } = await import("../client/planning-panel");
  const { scopedProjects } = await import("../shared/project-scope");
  const entry = (lane: string, horizon: "now" | "next" | "later" = "now") => ({
    lane,
    note: "",
    horizon,
  });
  const plan = (key: string, entries: ReturnType<typeof entry>[]) => ({
    project: key,
    version: 1,
    entries,
    author: null,
    createdAt: null,
  });
  const plans = [
    plan("consumer-b-v2", [entry("consumer-a"), entry("consumer-b")]),
    plan("project-a-accelerator", [entry("project-a-a"), entry("shared", "later")]),
    plan("other", [entry("other-a")]),
  ];
  const lanes = ["consumer-a", "consumer-b", "project-a-a", "shared", "other-a"].map((key) => ({
    key,
    title: `Lane ${key}`,
    aim: `Aim ${key}`,
    status: "active",
    liveByPhase: {},
    terminalCount: 0,
    recentOutcomes: [],
    lastActivityAt: null,
    repositories: [],
  }));
  const saves: Array<[string, string[]]> = [];
  function Harness({ compact, storage }: { compact: boolean; storage: ReturnType<typeof memory> }) {
    const [scope, setScope] = useProjectScope(() => storage);
    const [edits, setEdits] = React.useState<
      Record<string, { entries: ReturnType<typeof entry>[]; version: number }>
    >({});
    const planning = usePlanningLane(scope.projects, () => true);
    return h(
      React.Fragment,
      null,
      h(ProjectSelector, {
        projects,
        tasks: [],
        leads: [],
        value: scope.projects,
        onChange: (keys) => setScope({ ...scope, projects: keys }),
        onOpenChange: () => {},
        compact: false,
        c,
      }),
      h(PlanningTab, {
        c,
        compact,
        projectActivity: recentProjectActivity(projects),
        busy: false,
        step: planning.step,
        onStep: planning.setStep,
        selectedLane: planning.lane,
        onOpenLane: (lane, project) => {
          planning.setLane(lane, project);
          planning.setStep("lane");
        },
        lanes: lanes as never,
        edits,
        sections: scopedProjects(projects, scope.projects).map((project) => ({
          project,
          latest: plans.find((item) => item.project === project.key) as never,
          saved: plans.find((item) => item.project === project.key) as never,
        })),
        onEdit: (project, edit) => setEdits((all) => ({ ...all, [project]: edit })),
        onSave: (project, edit) => saves.push([project, edit.entries.map((item) => item.lane)]),
        onCancel: (project) =>
          setEdits((all) =>
            Object.fromEntries(Object.entries(all).filter(([key]) => key !== project)),
          ),
        lanePanel: h("Text", { accessibilityLabel: "Open lane" }, planning.lane),
      }),
    );
  }
  const fresh = () => {
    const storage = memory();
    storage.setItem("nucleus:project-scope", JSON.stringify({ projects: [], statusFilter: true }));
    return storage;
  };
  const sections = (ui: ReturnType<typeof mount>) =>
    ui.all(/^Plan for /).map((node) => node.props.accessibilityLabel);

  const wide = mount(h(Harness, { compact: false, storage: fresh() }));
  wide.press(/^Projects, /);
  wide.press(/^Project consumer-b-v2/);
  wide.press(/^Projects, /);
  wide.press(/^Project project-a-accelerator/, {
    nativeEvent: { shiftKey: true },
  });
  assert.equal(
    sections(wide).length,
    1,
    "two projects: one row each, and the first project's roadmap beside them",
  );
  assert.equal(wide.all(/^Project row /).length, 2);
  wide.press("Project row project-a-accelerator");
  wide.press("Project row consumer-b-v2");
  assert.deepEqual(sections(wide), ["Plan for consumer-b-v2"], "one roadmap at a time");
  assert.ok(wide.get("Planning project"), "the list and the roadmap side by side at the wide size");
  wide.press("Edit consumer-b-v2 plan");
  // #896 puts lane-order controls behind the per-step Move disclosure.
  wide.press("Move Lane consumer-a in consumer-b-v2");
  wide.press("Move Lane consumer-a down");
  wide.press("Save consumer-b-v2 plan");
  assert.deepEqual(
    saves,
    [["consumer-b-v2", ["consumer-b", "consumer-a"]]],
    "each section saves its own plan",
  );
  assert.equal(wide.query("Save project-a-accelerator plan"), undefined);
  wide.press("Clear project selection");
  assert.equal(wide.all(/^Project row /).length, 3, "none means all");
  wide.press(/^Project consumer-b-v2/);
  wide.press(/^Projects, /);
  wide.press(/^Project project-a-accelerator/, {
    nativeEvent: { shiftKey: true },
  });
  wide.press(/^Project other/, { nativeEvent: { shiftKey: true } });
  wide.press(/^Project consumer-b-v2/, { nativeEvent: { shiftKey: true } });
  wide.press(/^Project project-a-accelerator/, {
    nativeEvent: { shiftKey: true },
  });
  assert.deepEqual(sections(wide), ["Plan for other"], "one project in scope shows its roadmap");
  assert.equal(wide.all(/^Project row /).length, 1);

  const compact = mount(h(Harness, { compact: true, storage: fresh() }));
  compact.press(/^Projects, /);
  compact.press(/^Project consumer-b-v2/);
  compact.press(/^Projects, /);
  compact.press(/^Project project-a-accelerator/, {
    nativeEvent: { shiftKey: true },
  });
  compact.press("Project row project-a-accelerator");
  assert.deepEqual(sections(compact), ["Plan for project-a-accelerator"]);
  assert.equal(compact.query("Planning lane"), undefined, "compact has no lane pane");
  // Without a detail pane the lane opens in a modal over the plan (Tom, 2026-11-21).
  compact.press("Open lane Lane shared");
  assert.ok(compact.get("Lane detail"), "the lane opens in a modal");
  assert.ok(compact.get("Planning plan"), "the plan stays beneath it");
  assert.equal(compact.text().includes("shared"), true);
  compact.press("Close");
  assert.deepEqual(
    sections(compact),
    ["Plan for project-a-accelerator"],
    "same expansion after back",
  );
  compact.press("Open lane Lane project-a-a");
  compact.press(/^Project project-a-accelerator/, {
    nativeEvent: { shiftKey: true },
  });
  assert.equal(
    compact.query("Planning lane"),
    undefined,
    "a lane leaving the selection returns to the plan",
  );
  assert.deepEqual(sections(compact), ["Plan for consumer-b-v2"]);
});

test("Planning header carries no Park, Unpark, Delete or planner-missing suffix: they live in Settings → Projects", async () => {
  const { PlanningTab } = await import("../client/planning-panel");
  for (const project of [projects[1], { ...projects[0], owner: null, planner: null }]) {
    const ui = mount(
      h(PlanningTab, {
        sections: [{ project }],
        lanes: [],
        edits: {},
        selectedLane: "",
        step: "plan",
        compact: false,
        busy: false,
        lanePanel: null,
        onStep: () => {},
        onOpenLane: () => {},
        onEdit: () => {},
        onSave: () => {},
        onCancel: () => {},
        c,
      }),
    );
    for (const verb of ["Delete", "Park", "Unpark"])
      assert.equal(ui.query(`${verb} ${project.name}`), undefined, `${verb} left Planning`);
    assert.doesNotMatch(ui.text(), /planner missing/);
  }
});

test("chooser settings icon: closes the chooser and opens Settings at Projects; absent on a host without Settings", async () => {
  const { ProjectSelector } = await load();
  for (const compact of [false, true]) {
    let opened = 0;
    const ui = mount(
      h(ProjectSelector, {
        projects: [{ ...projects[0], owner: null }],
        tasks: [],
        leads: [],
        value: [],
        onChange: () => {},
        onOpenChange: () => {},
        onSettings: () => opened++,
        compact,
        c,
      }),
    );
    ui.press(/^Projects, /);
    const { control } = await import("../client/design");
    assert.equal(
      ui.get("Filter projects").props.style.flex,
      1,
      `${compact}: the search takes the row's remaining width`,
    );
    for (const label of ["Clear project selection", "Project settings"])
      assert.equal(
        ui.get(label).props.style.minWidth,
        control.height,
        `${compact}: ${label} is an icon control on the search's row`,
      );
    assert.equal(ui.query("Manage projects"), undefined, "Manage projects is gone");
    ui.press("Project settings");
    assert.equal(opened, 1);
    assert.equal(ui.query("Project selector"), undefined, `${compact}: the chooser closes`);
    const bare = mount(
      h(ProjectSelector, {
        projects,
        tasks: [],
        leads: [],
        value: [],
        onChange: () => {},
        onOpenChange: () => {},
        compact,
        c,
      }),
    );
    bare.press(/^Projects, /);
    assert.equal(bare.query("Project settings"), undefined);
    assert.ok(bare.get("Clear project selection"), "Clear stays usable on a host without Settings");
  }
});

test("1476 rendered: a legacy filter-off preference opens as all projects and Clear restores them", async () => {
  const { ProjectSelector, useProjectScope } = await load();
  const storage = memory();
  storage.setItem(
    "nucleus:project-scope",
    JSON.stringify({ projects: ["other"], statusFilter: false }),
  );
  let seen: ProjectScope | null = null;
  const actions = {
    park: () => Promise.resolve(),
    unpark: () => Promise.resolve(),
    rename: () => Promise.resolve(),
  };
  function Harness() {
    const [scope, setScope] = useProjectScope(() => storage);
    seen = scope;
    return h(ProjectSelector, {
      projects,
      tasks: [],
      leads: [],
      value: scope.projects,
      onChange: (keys: string[]) => setScope({ projects: keys }),
      projectActions: actions,
      onOpenChange: () => {},
      compact: false,
      c,
    });
  }
  const ui = mount(h(Harness));
  const stored = () => JSON.parse(storage.getItem("nucleus:project-scope")!);
  // The stored switch's off state is no selection now, so the board opens showing every project.
  assert.deepEqual(seen, { projects: [] }, "opens as all projects");
  assert.equal(ui.get(/^Projects, /).props.accessibilityLabel, "Projects, All projects");
  assert.deepEqual(stored(), { projects: [] }, "the retired flag is rewritten on load");
  assert.equal(ui.query("Enabled"), undefined, "the switch is retired");

  // A plain pick scopes the board at once, with no second switch to turn back on.
  ui.press(/^Projects, /);
  ui.press(/^Project consumer-b-v2/);
  assert.deepEqual(seen, { projects: ["consumer-b-v2"] });
  assert.deepEqual(stored(), { projects: ["consumer-b-v2"] });

  // Clear empties the selection, restores every project and keeps the picker open.
  ui.press(/^Projects, /);
  ui.press("Clear project selection");
  assert.deepEqual(seen, { projects: [] });
  assert.deepEqual(stored(), { projects: [] });
  assert.ok(ui.get("Project selector"), "the picker stays open");

  // Shift-clearing the last project restores all projects too.
  ui.press(/^Project other/);
  assert.deepEqual(seen, { projects: ["other"] });
  ui.press(/^Projects, /);
  ui.press(/^Project other/, { nativeEvent: { shiftKey: true } });
  assert.deepEqual(seen, { projects: [] }, "clearing the last key shows all projects");
});

// The selection that the header selector commits is rendered in board-project-lanes.

test("1544 rendered: the picker shows active / total counts, sorts by total and keeps the count in Rename", async () => {
  const { ProjectSelector } = await load();
  const now = Date.parse("2026-11-22T12:00:00.000Z");
  const iso = (ms: number) => new Date(ms).toISOString();
  const tasks = [
    { repository: "owner/other", repoPath: "/other", phase: "working" },
    { repository: "owner/other", repoPath: "/other", phase: "working" },
    { repository: "owner/consumer", repoPath: "/consumer", phase: "working" },
  ] as PlanningTask[];
  const leads = [
    ...["other-lead-1", "other-lead-2"].map((id) => ({
      id,
      title: id,
      state: "open",
      lanes: [],
      repositories: [repo("other")],
    })),
    {
      id: "consumer-lead",
      title: "Consumer lead",
      state: "open",
      lanes: [],
      repositories: [repo("consumer")],
    },
    {
      id: "project-a-papercut",
      title: "Project A papercut",
      state: "open",
      lanes: [],
      repositories: [repo("project-a")],
      tags: ["papercut"],
    },
  ] as unknown as Lead[];
  const activity = ["other", "consumer-b-v2"].map((key) => ({
    key,
    items: [
      { id: `${key}-a`, at: iso(now - 1000), executing: false },
      { id: `${key}-b`, at: iso(now - 1000), executing: false },
    ],
  }));
  const order = [
    "Project other, 2 active, 4 in total",
    "Project consumer-b-v2, 1 active, 2 in total",
    "Project project-a-accelerator, 0 active, 1 in total",
  ];
  // The wide and medium headers share the popover; the narrow header opens the modal.
  for (const compact of [false, true]) {
    const ui = mount(
      h(ProjectSelector, {
        projects,
        tasks,
        leads,
        projectActions: { rename: () => Promise.resolve() },
        projectActivity: activity,
        value: [],
        onChange: () => {},
        onOpenChange: () => {},
        compact,
        c,
      }),
    );
    ui.press(/^Projects, /);
    assert.ok(ui.get("Project selector"));
    assert.equal(
      ui.ofType("Modal").length,
      compact ? 1 : 0,
      compact ? "a modal at the narrow size" : "a popover at the wide size",
    );
    assert.deepEqual(
      ui
        .all(/^Project /)
        .filter((node) => node.props.accessibilityRole === "checkbox")
        .map((node) => node.props.accessibilityLabel),
      order,
      compact ? "the modal keeps the row order" : "the popover keeps the row order",
    );
    assert.match(ui.text(), /2 \/ 4/);
    assert.match(ui.text(), /1 \/ 2/);
    assert.match(ui.text(), /0 \/ 1/);
    if (!compact) {
      ui.press("Project actions for other");
      ui.press("Rename other");
      assert.ok(ui.get("Name for other"));
      assert.match(ui.text(), /2 \/ 4/, "Rename keeps the active / total count");
    }
  }
});

test("1909 the project filter is a borderless soft pill at rest, on hover and while filtering", async () => {
  const { ProjectSelector } = await load();
  const pill = (alpha: number) => `rgba(0, 0, 0, ${alpha})`;
  const props = (value: string[]) => ({
    projects,
    tasks: [],
    leads: [],
    value,
    onChange: () => {},
    onOpenChange: () => {},
    compact: false,
    c,
  });
  const ui = mount(h(ProjectSelector, props([])));
  const trigger = () => ui.get(/^Projects, /);
  assert.equal(trigger().props.style.borderWidth, undefined, "no border at rest");
  assert.equal(trigger().props.style.borderRadius, 8);
  assert.equal(
    trigger().props.style.backgroundColor,
    pill(0.045),
    "the trigger rests as a soft pill",
  );
  trigger().props.onHoverIn();
  assert.equal(trigger().props.style.backgroundColor, pill(0.08), "hover steps the pill up");
  trigger().props.onHoverOut();
  assert.equal(trigger().props.style.backgroundColor, pill(0.045));
  trigger().props.onFocus();
  assert.ok(
    ui
      .ofType("View")
      .find((node) => node.props.pointerEvents === "none" && node.props.style?.borderWidth === 2),
    "keyboard focus draws the trigger ring",
  );
  trigger().props.onBlur();
  ui.update(h(ProjectSelector, props(["consumer-b-v2"])));
  assert.equal(
    trigger().props.style.backgroundColor,
    pill(0.145),
    "a selected project takes the selected pill",
  );
  ui.press(/^Projects, /);
  assert.equal(
    trigger().props.style.backgroundColor,
    pill(0.145),
    "an open filter keeps the selected pill",
  );
});

void test("2005 mounted Rust-wire regression: ProjectSelector exercises projectPlanningCounts and Rust counts", async () => {
  const { readFileSync } = await import("node:fs");
  const { createRustBoardTransport, rustProjectActivity, rustSelectorCounts } =
    await import("../client/web/rust-board");
  const { ProjectSelector } = await load();
  const raw: unknown = JSON.parse(
    readFileSync(new URL("./fixtures/rust-task-order-rows.json", import.meta.url), "utf8"),
  );
  const rows = await createRustBoardTransport(async () => Response.json(raw)).list(
    new AbortController().signal,
  );
  const fixtureRepo = { origin: "example/board-fixture", path: "/board-fixture" };
  const activeProject = project("board-fixture", fixtureRepo);
  const idleProject = project("other", repo("other"));
  const rustProjects = [activeProject, idleProject];
  const openCount = rows.filter(
    (task) => task.phase !== "done" && task.phase !== "cancelled",
  ).length;
  assert.ok(openCount > 0 && rows.some((task) => task.phase === "done"));
  const planningTasks = rows.map((task) => ({
    id: task.identity.id,
    phase: task.phase,
    repoPath: "",
    repository: task.identity.repository,
  }));
  const activity = rustProjectActivity(rustProjects, rows, []);
  // Mode 1: exercise projectPlanningCounts with migrated PlanningTask rows projected from Rust wire.
  const counted = mount(
    h(ProjectSelector, {
      projects: rustProjects,
      tasks: planningTasks,
      leads: [],
      queuedCounts: [],
      projectActivity: activity,
      value: [],
      onChange: () => {},
      onOpenChange: () => {},
      compact: false,
      c,
    }),
  );
  try {
    counted.press(/^Projects, /);
    assert.ok(
      counted.get(`Project board-fixture, ${openCount} active, ${openCount} in total`),
      "projectPlanningCounts counts open migrated Rust-wire rows by origin and excludes done",
    );
    assert.ok(
      counted.get("Project other, 0 active, 0 in total"),
      "unrelated project stays at zero across migrated Rust-wire rows",
    );
  } finally {
    counted.update(h("View", null));
  }
  // Mode 2: live Rust board path passing precomputed rustSelectorCounts with empty tasks.
  const ui = mount(
    h(ProjectSelector, {
      projects: rustProjects,
      tasks: [],
      leads: [],
      queuedCounts: rustSelectorCounts(rustProjects, rows),
      projectActivity: activity,
      value: [],
      onChange: () => {},
      onOpenChange: () => {},
      compact: false,
      c,
    }),
  );
  try {
    ui.press(/^Projects, /);
    assert.ok(
      ui.get(`Project board-fixture, ${openCount} active, ${openCount} in total`),
      "active project counts live Rust-wire rows",
    );
    assert.ok(
      ui.get("Project other, 0 active, 0 in total"),
      "idle project stays at zero without TS TaskSummary rows",
    );
  } finally {
    ui.update(h("View", null));
  }
});
