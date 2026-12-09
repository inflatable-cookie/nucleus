import { poolSchema } from "../shared/schema/settings/pool";
import type { ProfileWeight } from "../shared/schema/settings/capability";
import { test } from "node:test";
import assert from "node:assert/strict";

import { mergeAvailability } from "../shared/pool";
const entry = (profileId: string, group = "subscription", weight: ProfileWeight = "default") =>
  poolSchema.parse({ profileId, group, weight, enabled: true });

void test("only the five rotation stops are valid and legacy fields stay rejected", () => {
  for (const stop of ["fewest", "fewer", "default", "more", "most"] as const)
    assert.equal(entry("a", "subscription", stop).weight, stop);
  assert.throws(
    () => poolSchema.parse({ ...entry("a"), weight: 1 }),
    "a bare integer is a legacy input, never a stored value",
  );
  assert.throws(() => poolSchema.parse({ ...entry("a"), weight: "heavy" }));
  assert.throws(
    () => poolSchema.parse({ ...entry("a"), cost: "low" }),
    "the retired Cost field is not part of the contract",
  );
});
const at = Date.parse("2026-12-08T12:00:00Z");
const inAnHour = new Date(at + 3_600_000).toISOString();
const inTwoHours = new Date(at + 7_200_000).toISOString();
const row = (
  group: string,
  retryAt: string | null,
  extra: { resetUnknown?: true; settingsPause?: true } = {},
) => ({ group, unavailable: true, reason: group, retryAt, ...extra });

void test("a merged pause row follows the cause that clears last, and a finished cause never hides another", () => {
  const settingsInAnHour = row("team", inAnHour, { settingsPause: true });
  const settingsInTwoHours = row("team", inTwoHours, { settingsPause: true });
  const limitInAnHour = row("team", inAnHour, { resetUnknown: true });
  const limitInTwoHours = row("team", inTwoHours, { resetUnknown: true });
  // The group returns only after its last cause, so its reason is that cause.
  assert.deepEqual(mergeAvailability([settingsInTwoHours], [limitInAnHour], at), [
    settingsInTwoHours,
  ]);
  assert.deepEqual(mergeAvailability([settingsInAnHour], [limitInTwoHours], at), [limitInTwoHours]);
  // A finished Settings pause never hides a limit still blocking the group.
  assert.deepEqual(mergeAvailability([settingsInAnHour], [limitInTwoHours], at + 3_600_001), [
    limitInTwoHours,
  ]);
  // With every cause finished the group is available.
  assert.deepEqual(mergeAvailability([settingsInAnHour], [limitInAnHour], at + 3_600_001), []);
  // An indefinite pause clears last of all.
  const indefinite = row("team", null, { settingsPause: true });
  assert.deepEqual(mergeAvailability([indefinite], [limitInTwoHours], at), [indefinite]);
  // One row per group, and none for an available one.
  assert.deepEqual(mergeAvailability([indefinite, indefinite], [], at), [indefinite]);
  assert.deepEqual(mergeAvailability([], [limitInAnHour], at + 3_600_001), []);
});
