import { plans as contract_plans, planSet as contract_planSet } from "../shared/board-contracts";
import { planEntriesSchema as contract_planEntriesSchema } from "../shared/schema/plans";
import assert from "node:assert/strict";
import { test } from "node:test";

import { createRustApi } from "../client/web/rust-api";
import { createRustAdapter } from "../client/web/rust-adapter";
import { required } from "./support/render";

/**
 * A native plan with more than 200 steps round-trips through the board's
 * production path (`queue.plans` read, `plan.set` save) and the native plan
 * route. The fake speaks the Rust wire shapes (`web/planning.rs` `PlanView`,
 * `store/planning/model.rs` `PlanLane`, `deny_unknown_fields`) and applies the
 * store's checks to writes: a known lane, no repeats, one-line `doneWhen` of at
 * most 300 UTF-16 units, and the expected version. The Rust service test
 * `native_plan_round_trips_more_than_two_hundred_steps` runs the same route on
 * the real store; this file keeps the board side honest.
 */

// `web/planning.rs` PLANNING_BODY_LIMIT: 6 * MAX_TEXT_BYTES + 64 KiB.
const NATIVE_PLAN_BODY_LIMIT = 6 * 4_000_000 + 64 * 1024;
const LANE_COUNT = 205;
const horizons = ["now", "next", "later"] as const;

function laneKey(index: number) {
  return `lane_${String(index).padStart(3, "0")}`;
}

function nativeLanes(count: number) {
  return Array.from({ length: count }, (_, index) => ({
    key: laneKey(index),
    version: 1,
    title: `Lane ${index}`,
    aim: `Aim ${index}`,
    document: `Document ${index}`,
    status: "open",
  }));
}

function seededPlan(count: number) {
  return Array.from({ length: count }, (_, index) => ({
    key: laneKey(index),
    horizon: horizons[index % 3],
    doneWhen: index % 4 === 0 ? `Shipped ${index}` : "",
    statusNote: `Note ${index}`,
  }));
}

function nativeFake(entries: ReturnType<typeof seededPlan>, stalledRunways = 0) {
  let version = 1;
  let lanes = entries;
  const documents = nativeLanes(LANE_COUNT);
  const writes: Array<{ bytes: number; body: unknown }> = [];

  function reject(status: number, error: string) {
    return Response.json({ error }, { status });
  }

  function planBody() {
    return {
      version,
      lanes,
      documents,
      idle: !lanes.some((entry) => entry.horizon === "now"),
      stalledRunways,
    };
  }

  function validateSave(input: {
    version: number;
    lanes: Array<{ key: string; horizon: string; doneWhen: string; statusNote: string }>;
  }) {
    if (input.version !== version) return "stale plan version";
    const keys = new Set<string>();
    for (const entry of input.lanes) {
      if (!documents.some((lane) => lane.key === entry.key)) return "unknown lane";
      if (keys.has(entry.key)) return "repeated lane";
      keys.add(entry.key);
      if (/[\r\n]/.test(entry.doneWhen) || entry.doneWhen.length > 300) {
        return "invalid completion criterion";
      }
    }
    return null;
  }

  const fetcher: typeof fetch = async (input, init) => {
    const path = String(input).replace("/api/engine", "");
    const method = init?.method ?? "GET";
    const json = (body: unknown) => Response.json(body);
    if (path === "/session") {
      return json({ id: "operator-session", canEditSettings: true, planningProjects: null });
    }
    if (path === "/settings/projects") {
      return json({
        settings: {
          value: {
            projects: {
              lantern: {
                name: "Lantern",
                archived: false,
                repositories: [{ origin: "example/lantern", path: "/work/lantern", base: "main" }],
              },
            },
          },
          revision: "1",
          configured: true,
        },
        resolvedPlanners: { lantern: null },
        archives: {},
      });
    }
    if (path === "/planning/lantern/milestones" && method === "GET") return json([]);
    if (path === "/planning/lantern/plan" && method === "GET") return json(planBody());
    if (path === "/planning/lantern/plan" && method === "PUT") {
      const body = String(init?.body ?? "");
      writes.push({ bytes: new TextEncoder().encode(body).length, body: JSON.parse(body) });
      const input = JSON.parse(body);
      const rejection = validateSave(input);
      if (rejection === "stale plan version") return reject(409, rejection);
      if (rejection) return reject(400, rejection);
      version += 1;
      lanes = input.lanes;
      return json({ version, lanes });
    }
    return reject(404, `unexpected ${method} ${path}`);
  };
  return {
    fetcher,
    writes,
    get version() {
      return version;
    },
    get lanes() {
      return lanes;
    },
  };
}

function boardEntries(lanes: ReturnType<typeof seededPlan>) {
  return lanes.map((entry) => ({
    lane: entry.key,
    note: entry.statusNote,
    horizon: entry.horizon,
    doneWhen: entry.doneWhen,
  }));
}

void test("the board plan read preserves the native stalled runway count", async () => {
  const native = nativeFake(seededPlan(2), 2);
  const adapter = createRustAdapter(createRustApi(native.fetcher));

  const [loaded] = await adapter.rpc(contract_plans, {});
  assert.equal(loaded?.stalledRunways, 2);
});

void test("a native plan of 205 steps keeps its exact order, count, version and fields across the board round trip", async () => {
  const native = nativeFake(seededPlan(LANE_COUNT));
  const adapter = createRustAdapter(createRustApi(native.fetcher));

  const [loaded] = await adapter.rpc(contract_plans, {});
  assert.equal(loaded?.project, "lantern");
  assert.equal(loaded?.version, 1);
  assert.equal(loaded?.savedEntries?.length, LANE_COUNT);
  assert.deepEqual(
    loaded?.savedEntries?.map((entry) => entry.lane),
    seededPlan(LANE_COUNT).map((entry) => entry.key),
  );

  // Edit through the board: move a step from before the old 200 cutoff past it,
  // change a note and a completion criterion on either side of it, then save.
  const edited = boardEntries(seededPlan(LANE_COUNT));
  const [moved] = edited.splice(10, 1);
  assert.ok(moved);
  edited.splice(202, 0, moved);
  required(edited[199], "the edited entry before the cutoff").note = "Edited before the cutoff";
  required(edited[201], "the edited entry across the cutoff").doneWhen = "Edited across the cutoff";
  required(edited[202], "the moved entry").horizon = "now";

  const saved = await adapter.rpc(contract_planSet, {
    project: "lantern",
    version: loaded.version,
    entries: edited,
    author: "operator",
  });
  assert.equal(saved.version, 2);

  const write = native.writes.at(-1)!;
  assert.ok(
    write.bytes < NATIVE_PLAN_BODY_LIMIT,
    `plan body ${write.bytes} bytes is within the native bound ${NATIVE_PLAN_BODY_LIMIT}`,
  );

  // Read back from the native service, not from the board's own copy.
  const stored = native.lanes;
  assert.equal(native.version, 2);
  assert.equal(stored.length, LANE_COUNT);
  assert.deepEqual(
    stored.map((entry) => entry.key),
    edited.map((entry) => entry.lane),
  );
  // After moving lane_010 to index 202: index 199 is lane_200, 201 is lane_202, 202 is lane_010.
  const source = required(seededPlan(LANE_COUNT)[200], "the source entry");
  assert.deepEqual(stored[199], {
    key: laneKey(200),
    horizon: source.horizon,
    doneWhen: source.doneWhen,
    statusNote: "Edited before the cutoff",
  });
  const across = required(stored[201], "the entry across the cutoff");
  assert.equal(across.key, laneKey(202));
  assert.equal(across.doneWhen, "Edited across the cutoff");
  const movedEntry = required(stored[202], "the moved entry");
  assert.equal(movedEntry.key, laneKey(10));
  assert.equal(movedEntry.horizon, "now");

  const reread = await adapter.rpc(contract_plans, {});
  assert.equal(reread[0]?.savedEntries?.length, LANE_COUNT);
  assert.deepEqual(
    reread[0]?.savedEntries?.map((entry) => entry.lane),
    edited.map((entry) => entry.lane),
  );
});

void test("the board refuses what the native store refuses, and no 205-step save is partial", async () => {
  const native = nativeFake(seededPlan(LANE_COUNT));
  const adapter = createRustAdapter(createRustApi(native.fetcher));
  const base = boardEntries(seededPlan(LANE_COUNT));

  const duplicate = [...base, { ...required(base[0], "the first entry") }];
  assert.equal(contract_planEntriesSchema.safeParse(duplicate).success, false);
  await assert.rejects(
    adapter.rpc(contract_planSet, {
      project: "lantern",
      version: 1,
      entries: duplicate,
      author: "operator",
    }),
  );

  const unknown = [...base.slice(0, -1), { ...base.at(-1)!, lane: "no_such_lane" }];
  await assert.rejects(
    adapter.rpc(contract_planSet, {
      project: "lantern",
      version: 1,
      entries: unknown,
      author: "operator",
    }),
  );

  const newline = base.map((entry, index) =>
    index === 150 ? { ...entry, doneWhen: "a\nb" } : entry,
  );
  assert.equal(contract_planEntriesSchema.safeParse(newline).success, false);

  const tooLong = base.map((entry, index) =>
    index === 150 ? { ...entry, doneWhen: "x".repeat(301) } : entry,
  );
  assert.equal(contract_planEntriesSchema.safeParse(tooLong).success, false);

  await assert.rejects(
    adapter.rpc(contract_planSet, {
      project: "lantern",
      version: 0,
      entries: base,
      author: "operator",
    }),
  );

  assert.equal(native.version, 1, "no refused save changed the native plan");
  assert.equal(native.lanes.length, LANE_COUNT);
});
