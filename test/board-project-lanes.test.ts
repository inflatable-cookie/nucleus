import assert from "node:assert/strict";
import { webcrypto } from "node:crypto";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { join } from "node:path";
import { test } from "node:test";
import { JSDOM } from "jsdom";

void test("built board keeps same-key lanes and item labels in their project", async (t) => {
  const root = await mkdtemp(join(process.env.TMPDIR!, "project-lanes-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const { buildEngineBoard } = await (new Function(
    "return import('../scripts/build-web.mjs')",
  )() as Promise<{ buildEngineBoard(path: string): Promise<void> }>);
  await buildEngineBoard(root);
  const script = await readFile(join(root, "app.js"), "utf8");
  const dom = new JSDOM('<div id="root"></div>', {
    url: "http://localhost/#token=" + "a".repeat(64),
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const projects = Object.fromEntries(
    ["alpha", "beta"].map((id) => [
      id,
      {
        name: id === "alpha" ? "Alpha" : "Beta",
        archived: false,
        repositories: [{ origin: `example/${id}`, path: `/work/${id}`, base: "main" }],
      },
    ]),
  );
  const snap = (value: unknown) => ({ configured: true, revision: "1", value });
  let alphaDocuments: unknown[] = [
    {
      key: "shared",
      version: 1,
      title: "Alpha lane",
      aim: "Alpha aim",
      document: "Alpha document",
      status: "open",
    },
  ];
  let stream: ReadableStreamDefaultController<Uint8Array> | undefined;
  const requests: string[] = [];
  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input);
    requests.push(path);
    if (path === "/api/engine/pair") return new Response(null, { status: 204 });
    if (path === "/api/engine/session")
      return Response.json({
        id: "fixture",
        canEditSettings: true,
      });
    if (path === "/api/engine/theme") return Response.json({ theme: null });
    if (path === "/api/engine/events")
      return new Response(
        new ReadableStream({
          start(controller) {
            stream = controller;
            init?.signal?.addEventListener(
              "abort",
              () => {
                try {
                  controller.close();
                } catch {}
              },
              { once: true },
            );
            controller.enqueue(new TextEncoder().encode("event: refresh\ndata: {}\n\n"));
          },
        }),
      );
    if (path === "/api/engine/tasks") return Response.json([]);
    if (path === "/api/engine/settings/profiles")
      return Response.json({
        ...snap({ profiles: [], pausedGroups: [] }),
        effectiveGroups: {},
      });
    if (path === "/api/engine/settings/hosts")
      return Response.json({
        settings: snap({ t3: null }),
        active: { endpoint: "", status: "reachable" },
      });
    if (path === "/api/engine/settings/projects")
      return Response.json({
        settings: snap({ projects }),
        resolvedPlanners: {},
      });
    if (path === "/api/engine/settings/dispatch")
      return Response.json(
        snap({
          usage: "normal",
          usageUntilMs: null,
          heavySlots: 2,
          totalSlots: 2,
          projectDefaultSlots: 2,
          projectSlotOverrides: {},
          mode: "running",
        }),
      );
    const match = path.match(/^\/api\/engine\/planning\/(alpha|beta)\/(.*)$/);
    if (match) {
      const [, id, route] = match;
      assert.ok(route);
      const title = id === "alpha" ? "Alpha" : "Beta";
      if (route === "plan")
        return Response.json({
          version: 1,
          idle: false,
          lanes: [{ key: "shared", horizon: "now", doneWhen: "", statusNote: "" }],
          documents:
            id === "alpha"
              ? alphaDocuments
              : [
                  {
                    key: "shared",
                    version: 1,
                    title: "Beta lane",
                    aim: "Beta aim",
                    document: "Beta document",
                    status: "open",
                  },
                ],
        });
      if (route === "milestones")
        return Response.json(
          id === "alpha"
            ? [
                {
                  projectId: id,
                  id: "release",
                  revision: 4,
                  title: "Alpha release",
                  scope: "",
                  targetKind: "release",
                  status: "open",
                  qaTaskId: "qa-alpha",
                  members: [
                    { laneKey: "shared", state: "active", laneStatus: "open", complete: false },
                  ],
                },
              ]
            : [],
        );
      if (route === "item-cards" || route === `items/${id}-item`) {
        const item = {
          id: `${id}-item`,
          title: `${title} item`,
          repositories: [`example/${id}`],
          kind: "lead",
          author: "Fixture",
          body: "Body",
          lanes: ["shared"],
          state: "open",
          version: 1,
        };
        const { body, author, ...card } = item;
        void author;
        return Response.json(route === "item-cards" ? [{ ...card, preview: body }] : item);
      }
      if (route.startsWith("decisions")) return Response.json([]);
      if (route.startsWith("history/item/")) return Response.json([]);
    }
    return Response.json({ error: `Unexpected ${path}` }, { status: 404 });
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
  const find = (label: string) =>
    dom.window.document.querySelector<HTMLElement>(`[aria-label="${label}"]`);
  const wait = async (check: () => boolean, why: string) => {
    const end = Date.now() + 5000;
    while (!check() && Date.now() < end) await new Promise((resolve) => setTimeout(resolve, 15));
    if (!check()) console.error("FAIL", why, dom.window.document.body.textContent, requests);
    assert.ok(check(), why);
  };
  const click = async (label: string) => {
    await wait(() => Boolean(find(label)), label);
    find(label)!.click();
  };
  const text = () => dom.window.document.body.textContent ?? "";
  dom.window.eval(`(() => { ${script} })()`);
  await click("Leads, 2");
  await click("Lead: Alpha item, Status: Open");
  await wait(() => text().includes("Alpha lane"), "Alpha item lane label");
  assert.doesNotMatch(find("Detail")?.textContent ?? "", /Beta lane/);
  await click("Lead: Beta item, Status: Open");
  await wait(
    () => (find("Detail")?.textContent ?? "").includes("Beta lane"),
    "Beta item lane label",
  );
  await click("Planning, 1 open lanes");
  await click("Projects, All projects");
  await click("Project Alpha, 0 active, 1 in total");
  await wait(
    () => (find("Milestone Alpha release")?.textContent ?? "").includes("open"),
    "built board shows the milestone status",
  );
  await click("Open lane Alpha lane");
  await wait(
    () => (find("Planning lane")?.textContent ?? "").includes("Alpha aim"),
    "ordinary Alpha selection",
  );
  // Beta plans the same lane key, but a lane belongs to its own project: its page lists only Alpha's plan,
  // so no other project's plan is offered from the Alpha lane.
  assert.equal(
    [...dom.window.document.querySelectorAll<HTMLElement>("[aria-label]")].find((node) =>
      /^Show the Beta/.test(node.getAttribute("aria-label") ?? ""),
    ),
    undefined,
    "the Alpha lane offers no Beta plan",
  );
  assert.match(text(), /Plans it’s in[\s\S]*Alpha/, "the lane page lists its own project's plan");
  await click("Projects, Alpha");
  await click("Project Beta, 0 active, 1 in total");
  await wait(
    () => !(find("Planning lane")?.textContent ?? "").includes("Alpha aim"),
    "scope switch closes Alpha lane",
  );
  await click("Browse all lanes");
  await click("Search lanes in all projects");
  await click("Open lane Alpha lane, Alpha, Active");
  await wait(
    () => (find("Planning lane")?.textContent ?? "").includes("Alpha aim"),
    "cross-scope search opens Alpha",
  );
  const before = requests.filter((path) => path === "/api/engine/planning/alpha/plan").length;
  alphaDocuments = [{ key: "shared" }];
  stream!.enqueue(new TextEncoder().encode("event: planning\ndata: {}\n\n"));
  await wait(
    () =>
      requests.filter((path) => path === "/api/engine/planning/alpha/plan").length >= before + 1,
    "partial refresh",
  );
  await wait(() => text().includes("alpha lane shared: version:"), "partial read reported");
  alphaDocuments = [
    {
      key: "shared",
      version: 1,
      title: "Alpha lane",
      aim: "Alpha aim",
      document: "Alpha document",
      status: "open",
    },
  ];
  const partialCount = requests.filter((path) => path === "/api/engine/planning/alpha/plan").length;
  stream!.enqueue(new TextEncoder().encode("event: planning\ndata: {}\n\n"));
  await wait(
    () =>
      requests.filter((path) => path === "/api/engine/planning/alpha/plan").length > partialCount &&
      (find("Planning lane")?.textContent ?? "").includes("Alpha aim"),
    "selection returns after partial read",
  );
  alphaDocuments = [];
  stream!.enqueue(new TextEncoder().encode("event: planning\ndata: {}\n\n"));
  await wait(
    () => !(find("Planning lane")?.textContent ?? "").includes("Alpha aim"),
    "complete read removes Alpha selection while Beta remains",
  );
});
