import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { join } from "node:path";
import { webcrypto } from "node:crypto";
import { JSDOM } from "jsdom";
import { buildEngineBoard } from "../../scripts/build-web.mjs";

const origin = process.env.BOARD_FIXTURE_ORIGIN;
const cookie = process.env.BOARD_FIXTURE_COOKIE;
assert.ok(origin && cookie);
const root = await mkdtemp(join(process.env.TMPDIR, "mounted-finished-"));
const dom = new JSDOM('<!doctype html><div id="root"></div>', {
  url: origin,
  runScripts: "dangerously",
  pretendToBeVisual: true,
});
const shutdown = new AbortController();
const request = async (path, method = "GET", body) => {
  const response = await fetch(origin + path, {
    method,
    headers: { cookie, origin, "x-nucleus-board": "1", "content-type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
    signal: shutdown.signal,
  });
  assert.ok(response.ok, `${method} ${path}: ${response.status} ${await response.clone().text()}`);
  return response.json();
};
const base = "/api/engine/planning/fixture-product";
const lane = (key) => `${base}/lanes/${key}`;
const step = (key, horizon, statusNote) => ({ key, horizon, doneWhen: "Finished", statusNote });
const first = [step("delivery", "now", "Original"), step("other", "next", "Keep this")];
const eventually = async (check, message) => {
  const deadline = Date.now() + 10000;
  while (!check() && Date.now() < deadline) await new Promise((resolve) => setTimeout(resolve, 20));
  assert.ok(check(), `${message}; page: ${dom.window.document.body.textContent ?? ""}`);
};
const control = (label) => dom.window.document.querySelector(`[aria-label="${label}"]`);
const click = async (label) => {
  await eventually(() => control(label)?.matches(':not(:disabled, [aria-disabled="true"])'), label);
  control(label).click();
};
try {
  for (const key of ["delivery", "other"])
    await request(lane(key), "PUT", {
      version: 0,
      title: key === "delivery" ? "Delivery" : "Other",
      aim: "Ship it",
      document: "Fixture",
    });
  await request(`${base}/plan`, "PUT", { version: 0, lanes: first });
  await request(`${lane("delivery")}/status`, "POST", { status: "done", note: "Landed safely" });
  const closed = await request(`${base}/plan`);
  assert.deepEqual(closed.lanes, first);
  assert.deepEqual(closed.activeLanes, [first[1]]);
  assert.equal(closed.finishedLanes[0].status, "done");
  assert.equal(typeof closed.finishedLanes[0].closedAtMs, "number");
  await buildEngineBoard(root);
  Object.assign(dom.window, {
    innerWidth: 1280,
    matchMedia: () => Object.assign(new dom.window.EventTarget(), { matches: true }),
    fetch: (input, options = {}) => {
      const headers = new Headers(options.headers);
      headers.set("cookie", cookie);
      headers.set("x-nucleus-board", "1");
      if (options.method && options.method !== "GET") headers.set("origin", origin);
      const signal = options.signal
        ? AbortSignal.any([shutdown.signal, options.signal])
        : shutdown.signal;
      return fetch(origin + String(input), { ...options, headers, signal });
    },
    TextDecoder,
    TextEncoder,
    AbortController,
  });
  Object.defineProperty(dom.window, "crypto", { value: webcrypto });
  Object.defineProperty(dom.window.HTMLCanvasElement.prototype, "getContext", {
    value: () => ({ fillStyle: "" }),
  });
  dom.window.eval(`(() => { ${await readFile(join(root, "app.js"), "utf8")} })()`);
  await eventually(
    () => Boolean(dom.window.document.querySelector('[aria-label^="Planning,"]')),
    "planning ready",
  );
  dom.window.document.querySelector('[aria-label^="Planning,"]').click();
  await click("Finished lanes, 1");
  await eventually(
    () => dom.window.document.body.textContent.includes("Landed safely"),
    "close note",
  );
  assert.ok(control("Next column")?.textContent.includes("Other"));
  assert.ok(!control("Now column")?.textContent.includes("Delivery"));
  await click("Reopen lane Delivery");
  await eventually(
    () => Boolean(control("Now column")?.textContent.includes("Delivery")),
    "reopened delivery",
  );
  const reopened = await request(`${base}/plan`);
  assert.deepEqual(reopened.activeLanes, first);
  assert.deepEqual(reopened.finishedLanes, []);
  await request(`${lane("delivery")}/status`, "POST", { status: "dropped", note: "Superseded" });
  await request(`${base}/plan`, "PUT", { version: 1, lanes: [first[1]] });
  const omitted = await request(`${base}/plan`);
  assert.equal(omitted.finishedLanes[0].status, "abandoned");
  assert.equal(omitted.finishedLanes[0].statusNote, "Original");
  assert.deepEqual(omitted.lanes, [first[1]]);
  const history = await request(`${base}/history/plan/fixture-product`);
  assert.deepEqual(history.find((row) => row.snapshot.version === 1).snapshot.lanes, first);
} finally {
  shutdown.abort();
  dom.window.close();
  await rm(root, { recursive: true, force: true });
}
