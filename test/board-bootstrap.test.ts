import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import { JSDOM } from "jsdom";

const waitFor = async (predicate: () => boolean) => {
  for (let i = 0; i < 100; i++) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  throw new Error("Board bootstrap did not settle");
};

test("built board gates an existing session on a new link", async (t) => {
  const directory = await mkdtemp(join(tmpdir(), "board-bootstrap-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  await promisify(execFile)(process.execPath, [
    "scripts/build-web.mjs",
    directory,
  ]);
  const bundle = await readFile(join(directory, "app.js"), "utf8");

  for (const scenario of [
    "refused",
    "transport",
    "timeout",
    "success",
    "tokenless",
  ] as const) {
    await t.test(scenario, async () => {
      const token =
        scenario === "tokenless" ? "" : "#token=synthetic-new-grant";
      const dom = new JSDOM('<div id="root"></div>', {
        url: `http://localhost:3000/settings${token}`,
        runScripts: "outside-only",
      });
      const { window } = dom;
      window.matchMedia = (query) => ({
        matches: false,
        media: query,
        onchange: null,
        addListener() {},
        removeListener() {},
        addEventListener() {},
        removeEventListener() {},
        dispatchEvent: () => true,
      });
      window.document.cookie = "nucleus_board=synthetic-old-session; Path=/";
      const calls: string[] = [];
      let pairSignal: AbortSignal | null | undefined;
      let themeSignal: AbortSignal | null | undefined;
      const realSetTimeout = window.setTimeout.bind(window);
      window.setTimeout = ((
        handler: TimerHandler,
        delay?: number,
        ...args: unknown[]
      ) =>
        realSetTimeout(
          handler,
          delay === 10_000 ? 20 : delay,
          ...args,
        )) as typeof window.setTimeout;
      window.fetch = async (input, init) => {
        const url = String(input);
        calls.push(url);
        if (url === "/api/engine/theme") {
          themeSignal = init?.signal;
          return new Response(JSON.stringify({ theme: null }), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        }
        if (url.endsWith("/pair")) {
          assert.equal(init?.method, "POST");
          assert.equal(
            new Headers(init?.headers).get("authorization"),
            "Bearer synthetic-new-grant",
          );
          assert.equal(new Headers(init?.headers).get("x-nucleus-board"), "1");
          pairSignal = init?.signal;
          if (scenario === "refused")
            return new Response(JSON.stringify({ error: "unauthorized" }), {
              status: 401,
            });
          if (scenario === "transport") throw new TypeError("network failed");
          if (scenario === "timeout") return new Promise<Response>(() => {});
          return new Response(null, { status: 204 });
        }
        // An existing session could provide previous board data if mounted.
        return new Response(
          JSON.stringify({
            id: "previous-session",
            canEditSettings: true,
            planningProjects: null,
            marker: "Previous board data",
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      };
      window.eval(bundle);
      assert.equal(window.location.hash, "");
      assert.equal(window.location.pathname, "/settings");
      if (scenario === "success" || scenario === "tokenless") {
        await waitFor(() => calls.some((url) => !url.endsWith("/pair")));
        assert.equal(calls[0].endsWith("/pair"), scenario === "success");
        if (scenario === "success") {
          await waitFor(() => calls.includes("/api/engine/theme"));
          assert.ok(
            themeSignal,
            "the theme request receives its cancellation signal",
          );
        }
      } else {
        await waitFor(() =>
          Boolean(window.document.querySelector('[role="alert"]')),
        );
        const text = window.document.body.textContent ?? "";
        assert.match(text, /nucleus ui/);
        assert.match(
          text,
          scenario === "refused"
            ? /refused or has expired/
            : /Could not connect/,
        );
        assert.doesNotMatch(
          text,
          /Previous board data|synthetic-new-grant|previous-session/,
        );
        assert.deepEqual(calls, ["/api/engine/pair"]);
        if (scenario === "timeout") assert.equal(pairSignal?.aborted, true);
      }
      dom.window.close();
    });
  }
});
