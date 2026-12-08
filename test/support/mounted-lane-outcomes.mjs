import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { join } from "node:path";
import { JSDOM } from "jsdom";
import { buildEngineBoard } from "../../scripts/build-web.mjs";

const origin = process.env.BOARD_FIXTURE_ORIGIN;
const cookie = process.env.BOARD_FIXTURE_COOKIE;
assert.ok(origin && cookie);
const root = await mkdtemp(join(process.env.TMPDIR, "mounted-lane-outcomes-"));
const dom = new JSDOM('<!doctype html><div id="root"></div>', {
  url: origin,
  runScripts: "dangerously",
  pretendToBeVisual: true,
});
const shutdown = new AbortController();
const requests = [];
const fetcher = (input, options = {}) => {
  const path = String(input);
  requests.push(path);
  const headers = new Headers(options.headers);
  headers.set("cookie", cookie);
  headers.set("x-nucleus-board", "1");
  if (options.method && options.method !== "GET") headers.set("origin", origin);
  const signal = options.signal
    ? AbortSignal.any([shutdown.signal, options.signal])
    : shutdown.signal;
  return fetch(origin + path, { ...options, headers, signal });
};
const eventually = async (check, message) => {
  const deadline = Date.now() + 8000;
  while (!check() && Date.now() < deadline) await new Promise((resolve) => setTimeout(resolve, 20));
  assert.ok(check(), `${message}; page: ${dom.window.document.body.textContent ?? ""}`);
};
const control = (label) => dom.window.document.querySelector(`[aria-label="${label}"]`);
const click = async (label) => {
  await eventually(
    () => control(label)?.matches(':not(:disabled, [aria-disabled="true"])'),
    `enabled control: ${label}`,
  );
  control(label).click();
};
try {
  await buildEngineBoard(root);
  Object.assign(dom.window, {
    matchMedia: () => Object.assign(new dom.window.EventTarget(), { matches: true }),
    fetch: fetcher,
    TextDecoder,
    TextEncoder,
    AbortController,
  });
  dom.window.eval(`(() => { ${await readFile(join(root, "app.js"), "utf8")} })()`);
  await click("Planning, 1 open lanes");
  await click("Open lane Delivery");
  await eventually(() => {
    const finished = control("Recently finished");
    const text = finished?.textContent ?? "";
    return text.includes("Merged PR fixture") && text.includes("Report-only fixture");
  }, "Recently finished renders both terminal outcomes");
  const finished = control("Recently finished");
  assert.match(finished.textContent ?? "", /2 in total/);
  const rows = [...(finished.lastElementChild?.children ?? [])].map(
    (node) => node.textContent ?? "",
  );
  assert.equal(rows.length, 2, `expected 2 outcome rows, got ${JSON.stringify(rows)}`);
  assert.match(rows[0], /Merged PR fixture/);
  assert.match(rows[0], /PR #1/);
  assert.doesNotMatch(rows[0], /No pull request/);
  assert.match(rows[1], /Report-only fixture/);
  assert.match(rows[1], /No pull request/);
  assert.deepEqual(
    requests.filter((path) => path.startsWith("/api/engine/tasks/")),
    [],
    "Recently finished must not issue per-task detail fetches",
  );
} finally {
  shutdown.abort();
  dom.window.close();
  await rm(root, { recursive: true, force: true });
}
