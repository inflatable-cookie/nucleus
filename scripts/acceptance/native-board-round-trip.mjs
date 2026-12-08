// Drives the built board in Chrome through one pairing, two plan edits and one save,
// then re-reads the plan through the board's own route.
//
// The Rust test in nucleus-service (built_board_round_trips_a_plan_of_more_than_two_hundred_steps)
// starts the native router on loopback, serves the built board, and checks this driver's
// report against the order it computes itself. The test is ignored by default; run it with
// --run-ignored ignored-only and these inputs:
//   NUCLEUS_BOARD_ASSETS   directory holding the built board (index.html, app.js)
//   NUCLEUS_BOARD_DRIVER   absolute path to this file
//   NUCLEUS_PLAYWRIGHT_CORE  absolute path to the playwright-core entry module
//   NUCLEUS_CHROME         optional Chrome executable (defaults to the installed Google Chrome)
import { writeFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";

const env = process.env;
for (const name of [
  "NUCLEUS_BOARD_URL",
  "NUCLEUS_BOARD_OUTPUT",
  "NUCLEUS_BOARD_PROJECT",
  "NUCLEUS_PLAYWRIGHT_CORE",
]) {
  if (!env[name]) throw new Error(`${name} is required`);
}
const project = env.NUCLEUS_BOARD_PROJECT;
const playwright = await import(pathToFileURL(env.NUCLEUS_PLAYWRIGHT_CORE).href);
const chromium = playwright.chromium ?? playwright.default.chromium;
// Installed Google Chrome by default; NUCLEUS_CHROME names another executable.
const launch = env.NUCLEUS_CHROME ? { executablePath: env.NUCLEUS_CHROME } : { channel: "chrome" };
const browser = await chromium.launch({ ...launch, headless: true });
const page = await browser.newPage({ viewport: { width: 1400, height: 1000 } });
const planUrl = "/planning/local-fixture/plan";
const saves = [];
page.on("request", (request) => {
  if (request.method() === "PUT" && request.url().includes(planUrl)) {
    const body = request.postDataBuffer();
    saves.push({ bytes: body?.length ?? 0, body: body ? JSON.parse(body.toString("utf8")) : null });
  }
});
const savedStatus = [];
page.on("response", (response) => {
  if (response.request().method() === "PUT" && response.url().includes(planUrl))
    savedStatus.push(response.status());
});

const label = (name) => page.getByLabel(name, { exact: true });
const moveDown = async (lane, times) => {
  for (let step = 0; step < times; step += 1) {
    await label(`Move ${lane} in ${project}`).click();
    await label(`Move ${lane} down`).click();
  }
};

try {
  await page.goto(env.NUCLEUS_BOARD_URL);
  await page
    .getByLabel(/^Planning, /)
    .first()
    .click();
  await label(`Project row ${project}`).click();
  await label(`Edit ${project} plan`).click();
  // Lane 198 moves down six places, across the old cutoff at 200.
  await moveDown("Lane 198", 6);
  // Lane 000 moves to Next. With no Later steps in the plan it lands at the end.
  await label(`Move Lane 000 in ${project}`).click();
  await label(`Move Lane 000 to Next in ${project}`).click();
  const saving = page.waitForResponse(
    (response) => response.request().method() === "PUT" && response.url().includes(planUrl),
  );
  await label(`Save ${project} plan`).click();
  await saving;
  const boardReadBack = await page.evaluate(async (path) => {
    const response = await fetch(`/api/engine${path}`, { headers: { "x-nucleus-board": "1" } });
    return { status: response.status, ...(await response.json()) };
  }, planUrl);
  await writeFile(
    env.NUCLEUS_BOARD_OUTPUT,
    JSON.stringify({
      savedRequest: { status: savedStatus.at(-1), ...saves.at(-1) },
      boardReadBack,
    }),
  );
} catch (error) {
  await page.screenshot({ path: env.NUCLEUS_BOARD_OUTPUT + ".error.png" });
  throw error;
} finally {
  await browser.close();
}
