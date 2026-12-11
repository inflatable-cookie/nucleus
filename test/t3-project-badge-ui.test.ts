import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { mount, installNativeStubs, type HostNode } from "./support/render";
import { generatedProjectBadge, projectBadgeWebStyle } from "../shared/t3/project-badge";

/**
 * nucleus#1450: a board row shows the generated T3 project badge on its project line in the
 * colours of the surface's mode, and keeps the folder icon when no badge applies. The
 * project line is mounted on its own, as the board's own rows render it.
 * nucleus#1487: the stub style is the browser-safe conversion (sRGB foreground plus the
 * same entry at 14% alpha), because react-native-web drops the pinned `oklch()` and
 * `color-mix()` declarations. The real RN Web emission is covered by
 * `test/t3-project-badge-web.test.ts`.
 */
installNativeStubs();
type CardsModule = typeof import("../client/board/cards");
type LeadsModule = typeof import("../client/board/triage-lead-card");
let cards: CardsModule;
let leads: LeadsModule;
const load = async () => {
  [cards, leads] = await Promise.all([
    import("../client/board/cards"),
    import("../client/board/triage-lead-card"),
  ]);
  return cards;
};

const h = React.createElement;
const dark = {
  accent: "#8caaff",
  accentForeground: "#101521",
  surface0: "#111318",
  surface1: "#1a1d24",
  surface2: "#252932",
  border: "#39404b",
  foreground: "#f1f3f5",
  foregroundMuted: "#a5acb8",
  statusSuccess: "#71c99a",
  statusWarning: "#e9bc68",
  statusDanger: "#ef8282",
} as const;
const light = {
  ...dark,
  surface0: "#f6f7f9",
  surface1: "#ffffff",
  foreground: "#15181d",
  foregroundMuted: "#5b6472",
} as const;

const PROJECT = "biock-aase";

/** The project line a live board row draws, mounted under an inert wrapper. */
function mountProject(c: unknown, badge?: { monogram: string; color: string } | null) {
  return mount(
    h((props: { children: React.ReactNode }) => props.children, {
      children: h(cards.CardProject as never, { name: PROJECT, c, badge }),
    }),
  );
}

/** The monogram's text node, and the colour its style resolves to. */
function monogramNode(ui: ReturnType<typeof mount>, monogram: string): HostNode | undefined {
  return ui.ofType("Text").find((node) => node.children.join("") === monogram);
}

void test("a matched T3 project shows its monogram in the dark surface's colour", async () => {
  await load();
  const ui = mountProject(dark, { monogram: "BA", color: "fuchsia" });
  try {
    const node = monogramNode(ui, "BA");
    assert.ok(node, "the monogram is drawn");
    assert.equal(
      node.props.style.color,
      "rgb(237, 106, 255)",
      "dark surfaces use the converted 400 text value",
    );
    assert.equal(node.props.style.fontFamily, "monospace");
    assert.equal(
      node.props.style.backgroundColor,
      "rgba(237, 106, 255, 0.14)",
      "the tint is the same entry at 14% alpha",
    );
    assert.match(ui.text(), /biock-aase/, "the project name stays the label");
  } finally {
    ui.update(h("View", null));
  }
});

void test("a light surface uses the 600 text value for the same badge", async () => {
  await load();
  const ui = mountProject(light, { monogram: "BA", color: "fuchsia" });
  try {
    const node = monogramNode(ui, "BA");
    assert.equal(
      node?.props.style.color,
      "rgb(200, 0, 222)",
      "light surfaces use the converted 600 text value",
    );
    assert.equal(node?.props.style.backgroundColor, "rgba(200, 0, 222, 0.14)");
  } finally {
    ui.update(h("View", null));
  }
});

void test("without a badge the project line keeps the folder icon and draws no monogram", async () => {
  await load();
  const ui = mountProject(dark);
  try {
    assert.equal(monogramNode(ui, "BA"), undefined);
    assert.equal(
      ui
        .ofType("Text")
        .some(
          (node) =>
            typeof node.props.style?.backgroundColor === "string" &&
            node.props.style.backgroundColor.endsWith(", 0.14)"),
        ),
      false,
      "no badge draws no tint",
    );
    assert.match(ui.text(), /biock-aase/);
  } finally {
    ui.update(h("View", null));
  }
});

const leadCard = (
  id: string,
  title: string,
  tags: string[],
  repositories: Array<{ origin: string; path: string }>,
) => ({
  id,
  title,
  preview: "",
  repositories,
  lanes: [],
  tags,
  state: "open" as const,
  version: 1,
});

void test("a lead without repositories keeps its project mark from projectKey", async () => {
  await load();
  const projectKey = "build-lab";
  const expected = generatedProjectBadge(projectKey);
  const ui = mount(
    h(leads.TriageLeadCard, {
      lead: {
        id: "lead-no-repos",
        projectKey,
        title: "Repository-less lead",
        preview: "",
        repositories: [],
        lanes: [],
        tags: [],
        state: "open",
        version: 1,
        parked: null,
        promotedTaskId: null,
        dispatchedTask: null,
      },
      selected: false,
      c: dark,
      onSelectLead: () => {},
      onSelectPapercut: () => {},
    }),
  );
  try {
    assert.ok(monogramNode(ui, expected.monogram), "the project badge is drawn from its key");
    assert.match(ui.text(), /build-lab/, "the project key remains visible as the label");
    assert.equal(
      ui.ofType("Icon").some((node) => node.props.name === "Folder"),
      false,
    );
  } finally {
    ui.update(h("View", null));
  }
});

void test("lead and papercut cards share the project line's badge rendering in dark and light surfaces and keep opening actions", async () => {
  await load();
  const repoPath = "/synthetic/repos/biock-aase";
  const repositoryBadges = {
    [repoPath]: { monogram: "BA", color: "fuchsia" },
  } as const;
  const projectForRepository = (path: string) =>
    path === repoPath ? { name: "Biock Aase" } : undefined;

  for (const [surface, expectedColor, expectedBg] of [
    [dark, "rgb(237, 106, 255)", "rgba(237, 106, 255, 0.14)"],
    [light, "rgb(200, 0, 222)", "rgba(200, 0, 222, 0.14)"],
  ] as const) {
    const projectUi = mountProject(surface, repositoryBadges[repoPath]);
    const projectNode = monogramNode(projectUi, "BA");
    const opened: string[] = [];
    const leadUi = mount(
      h(leads.TriageLeadCard as never, {
        lead: leadCard("lead-1", "Lead card", [], [{ origin: "owner/biock-aase", path: repoPath }]),
        projectForRepository,
        repositoryBadges,
        selected: false,
        c: surface as never,
        onSelectLead: (id: string) => opened.push(`lead:${id}`),
        onSelectPapercut: (id: string) => opened.push(`papercut:${id}`),
      }),
    );
    const cutUi = mount(
      h(leads.TriageLeadCard as never, {
        lead: leadCard(
          "cut-1",
          "Papercut card",
          ["papercut"],
          [{ origin: "owner/biock-aase", path: repoPath }],
        ),
        projectForRepository,
        repositoryBadges,
        selected: false,
        c: surface as never,
        onSelectLead: (id: string) => opened.push(`lead:${id}`),
        onSelectPapercut: (id: string) => opened.push(`papercut:${id}`),
      }),
    );
    try {
      for (const cardUi of [leadUi, cutUi]) {
        const node = monogramNode(cardUi, "BA");
        assert.ok(node, "the monogram is drawn");
        assert.deepEqual(
          node.props.style,
          projectNode?.props.style,
          "lead and papercut share the project line's badge style",
        );
        assert.equal(node.props.style.color, expectedColor);
        assert.equal(node.props.style.backgroundColor, expectedBg);
        assert.match(cardUi.text(), /Biock Aase/, "the project name stays visible");
      }
      assert.match(leadUi.text(), /Lead/);
      assert.match(cutUi.text(), /Papercut/);
      leadUi.press(/^Lead: Lead card, Status: Open$/);
      cutUi.press(/^Papercut: Papercut card, Status: Open$/);
      assert.deepEqual(opened, ["lead:lead-1", "papercut:cut-1"]);
    } finally {
      projectUi.update(h("View", null));
      leadUi.update(h("View", null));
      cutUi.update(h("View", null));
    }
  }
});

void test("multi-project cards badge only unambiguous projects and never choose a badge by repository order", async () => {
  await load();
  const repoA = { origin: "owner/alpha", path: "/repos/alpha" };
  const repoB = { origin: "owner/beta", path: "/repos/beta" };
  const repoC = { origin: "owner/gamma", path: "/repos/gamma" };
  const projectForRepository = (path: string) =>
    path === repoA.path
      ? { name: "Alpha" }
      : path === repoB.path
        ? { name: "Beta" }
        : { name: "Alpha" };
  const repositoryBadges = {
    [repoA.path]: { monogram: "AL", color: "amber" },
  } as const;

  const forward = mount(
    h(leads.TriageLeadCard as never, {
      lead: leadCard("lead-fwd", "Cross project", [], [repoA, repoB]),
      projectForRepository,
      repositoryBadges,
      selected: false,
      c: dark as never,
      onSelectLead: () => {},
      onSelectPapercut: () => {},
    }),
  );
  const reverse = mount(
    h(leads.TriageLeadCard as never, {
      lead: leadCard("lead-rev", "Cross project", [], [repoB, repoA]),
      projectForRepository,
      repositoryBadges,
      selected: false,
      c: dark as never,
      onSelectLead: () => {},
      onSelectPapercut: () => {},
    }),
  );
  const conflictedSameProject = mount(
    h(leads.TriageLeadCard as never, {
      lead: leadCard("lead-same", "Same project split", [], [repoA, repoC]),
      projectForRepository,
      repositoryBadges,
      selected: false,
      c: dark as never,
      onSelectLead: () => {},
      onSelectPapercut: () => {},
    }),
  );
  try {
    assert.ok(monogramNode(forward, "AL"));
    assert.ok(monogramNode(reverse, "AL"));
    assert.equal(
      forward.ofType("Icon").filter((node) => node.props.name === "Folder").length,
      1,
      "unmatched project keeps folder",
    );
    assert.equal(
      reverse.ofType("Icon").filter((node) => node.props.name === "Folder").length,
      1,
      "repository order never changes badge assignment",
    );
    assert.match(forward.text(), /Alpha,\s*.*Beta/);
    assert.match(reverse.text(), /Beta,\s*.*Alpha/);
    assert.equal(
      monogramNode(conflictedSameProject, "AL"),
      undefined,
      "same project with unmatched sibling repo keeps folder instead of picking by order",
    );
    assert.equal(
      conflictedSameProject.ofType("Icon").filter((node) => node.props.name === "Folder").length,
      1,
    );
  } finally {
    forward.update(h("View", null));
    reverse.update(h("View", null));
    conflictedSameProject.update(h("View", null));
  }
});

void test("Rust rows use the known project badge when its repository refinements disagree", async () => {
  const { CardProject } = await load();
  const { TriageLeadCard } = leads;
  const repoA = { origin: "owner/alpha", path: "/repos/alpha" };
  const repoB = { origin: "owner/beta", path: "/repos/beta" };
  const project = { key: "build-lab", name: "Build Lab" };
  const expected = generatedProjectBadge(project.name);
  const refined = { monogram: "RT", color: "amber" } as const;
  for (const repositories of [[repoA, repoB], [repoB, repoA], [repoA]]) {
    const ui = mount(
      h((props) => props.children, {
        children: h(TriageLeadCard, {
          lead: {
            id: "lead-1",
            title: "Lead title",
            preview: "",
            repositories,
            lanes: [],
            tags: [],
            state: "open",
            version: 1,
            parked: null,
            promotedTaskId: null,
            dispatchedTask: null,
          },
          selected: false,
          onSelectLead: () => {},
          onSelectPapercut: () => {},
          c: dark,
          projectForRepository: () => project,
          repositoryBadges: { [repoA.path]: refined, [repoB.path]: expected },
        }),
      }),
    );
    try {
      const badge = repositories.length === 1 ? refined : expected;
      assert.equal(
        monogramNode(ui, badge.monogram)?.props.style.color,
        projectBadgeWebStyle(badge, true).color,
      );
      assert.ok(!ui.ofType("Icon").some((node) => node.props.name === "Folder"));
    } finally {
      ui.update(h("View", null));
    }
  }
  const ui = mount(
    h((props) => props.children, {
      children: h(CardProject, { name: project.name, projectKey: project.key, c: dark }),
    }),
  );
  try {
    assert.equal(
      monogramNode(ui, expected.monogram)?.props.style.color,
      projectBadgeWebStyle(expected, true).color,
    );
  } finally {
    ui.update(h("View", null));
  }
});
