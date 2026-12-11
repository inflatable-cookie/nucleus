import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { join } from "node:path";
import { JSDOM } from "jsdom";
import { buildEngineBoard } from "../../scripts/build-web.mjs";

const origin = process.env.BOARD_FIXTURE_ORIGIN;
const cookie = process.env.BOARD_FIXTURE_COOKIE;
assert.ok(origin && cookie);
const taskPath = "/api/engine/tasks/report-cutover";
const reason = "Accepted after the shell reconnected";
const refusal = "turn or input state is unknown";
const root = await mkdtemp(join(process.env.TMPDIR, "mounted-shell-refusal-"));
const dom = new JSDOM('<!doctype html><div id="root"></div>', {
  url: origin,
  runScripts: "dangerously",
  pretendToBeVisual: true,
});
const shutdown = new AbortController();
const commands = [];
const replies = [];
const fetcher = async (input, options = {}) => {
  const path = String(input);
  const isCommand = options.method === "POST" && path.endsWith("/commands");
  if (isCommand) {
    commands.push(typeof options.body === "string" ? JSON.parse(options.body) : options.body);
  }
  const headers = new Headers(options.headers);
  headers.set("cookie", cookie);
  headers.set("x-nucleus-board", "1");
  if (options.method && options.method !== "GET") headers.set("origin", origin);
  const signal = options.signal
    ? AbortSignal.any([shutdown.signal, options.signal])
    : shutdown.signal;
  const response = await fetch(origin + path, { ...options, headers, signal });
  if (isCommand) replies.push(`${response.status} ${await response.clone().text()}`);
  return response;
};
const eventually = async (check, message) => {
  const deadline = Date.now() + 8000;
  while (!check() && Date.now() < deadline) {
    await new Promise((resolve) => {
      setTimeout(resolve, 20);
    });
  }
  assert.ok(check(), `${message}; page: ${text()}`);
};
const text = () => dom.window.document.body.textContent ?? "";
const control = (label) => dom.window.document.querySelector(`[aria-label="${label}"]`);
const click = async (label) => {
  await eventually(
    () => control(label)?.matches(':not(:disabled, [aria-disabled="true"])'),
    `enabled control: ${label}`,
  );
  control(label).click();
};
const setField = (element, value) => {
  Object.getOwnPropertyDescriptor(dom.window.HTMLInputElement.prototype, "value").set.call(
    element,
    value,
  );
  element.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
};
const readTask = async () => (await fetcher(taskPath)).json();
const acceptedTask = async () => {
  const deadline = Date.now() + 8000;
  let last = null;
  while (Date.now() < deadline) {
    last = await readTask();
    if (last.phase === "done") return last;
    await new Promise((resolve) => {
      setTimeout(resolve, 50);
    });
  }
  assert.fail(
    `the board's acceptance did not reach done; last phase ${last?.phase}; replies ${JSON.stringify(replies)}; page: ${text()}`,
  );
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
  await click("In review, 1");
  await click("#1, Milestone QA");
  await eventually(() => control("Report ready"), "report ready attention");
  const shown = await readTask();
  assert.equal(shown.phase, "report_ready");
  const delivered = shown.report.delivery.artifact;
  assert.ok(delivered, "the report shows its delivered artifact");

  await click("Complete");
  await eventually(() => control("Acceptance reason"), "acceptance reason field");
  setField(control("Acceptance reason"), reason);

  // The first acceptance meets an unknown shell: the engine refuses it and the board says why.
  await click("Accept report");
  await eventually(() => replies.length === 1, "the first acceptance is answered");
  await eventually(() => text().includes(refusal), "the refusal is shown on the board");
  assert.equal(commands.length, 1, `expected one command, got ${JSON.stringify(commands)}`);
  assert.match(replies[0], /^503 /, "the shell refusal is a 503");
  assert.equal((await readTask()).phase, "report_ready", "a refused acceptance changes nothing");

  // The shell has reconnected by now, so the same acceptance goes through unchanged.
  await click("Accept report");
  await eventually(() => replies.length === 2, "the retried acceptance is answered");
  assert.deepEqual(Object.keys(commands[1]), ["done"], "the intended action is Complete");
  assert.equal(commands[1].done.version, shown.version, "accepts the version on screen");
  assert.deepEqual(
    commands[1].done.artifact,
    delivered,
    "accepts the exact artifact the report shows",
  );
  assert.equal(commands[1].done.reason, reason);
  assert.deepEqual(commands[0], commands[1], "the retry repeats the refused command");
  assert.match(replies[1], /^200 /, "the retried acceptance is accepted");
  assert.equal((await acceptedTask()).phase, "done");
} finally {
  shutdown.abort();
  dom.window.close();
  await rm(root, { recursive: true, force: true });
}
