import { poolSchema } from "../shared/schema/settings/pool";
import type { ProfileWeight } from "../shared/schema/settings/capability";
import { test } from "node:test";
import assert from "node:assert/strict";

import { checkPoolEntries, mergeAvailability, saveProfileSettings } from "../shared/pool";
const entry = (profileId: string, group = "subscription", weight: ProfileWeight = "default") =>
  poolSchema.parse({ profileId, group, weight, enabled: true });
test("profiles in one subscription may carry different weights and a save preserves its own", () => {
  const pool = [entry("a"), entry("b", "subscription", "most"), entry("c", "other")];
  const [first] = pool;
  assert.ok(first);
  const saved = saveProfileSettings(pool, { ...first, weight: "more" });
  assert.equal(saved.find((p) => p.profileId === "a")?.weight, "more");
  assert.equal(saved.find((p) => p.profileId === "b")?.weight, "most");
  assert.equal(saved.find((p) => p.profileId === "c")?.weight, "default");
  const moved = saveProfileSettings(saved, {
    ...saved.find((p) => p.profileId === "a")!,
    group: "new",
  });
  assert.equal(moved.at(-1)?.weight, "more");
  assert.equal(moved.at(-1)?.group, "new");
  assert.equal(moved.find((p) => p.profileId === "b")?.weight, "most");
  assert.equal(moved.find((p) => p.profileId === "c")?.weight, "default");
});
test("a brand-new profile saves at the Default weight and only the five stops are valid", () => {
  const settings = {
    profileId: "new",
    enabled: true,
    group: "subscription",
    weight: "default" as const,
  };
  assert.equal(
    saveProfileSettings([entry("a", "subscription", "most")], settings).at(-1)?.weight,
    "default",
  );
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
test("a stale entry for a profile gone from Paseo does not block other pool saves, but a new or changed one is refused", () => {
  const stale = { ...entry("gone", "opencode-go"), enabled: false };
  const stored = [entry("a"), stale];
  const known = new Set(["a", "b"]);
  // The live shape: changing 'a' re-sends the whole pool, including the untouched stale entry.
  const [firstStored] = stored;
  assert.ok(firstStored);
  const edited = saveProfileSettings(stored, { ...firstStored, weight: "most" });
  assert.doesNotThrow(() => checkPoolEntries(edited, known, stored));
  // Key order from a different surface does not make an unchanged entry look changed.
  const reordered = edited.map((e) => Object.fromEntries(Object.entries(e).reverse()) as typeof e);
  assert.doesNotThrow(() => checkPoolEntries(reordered, known, stored));
  assert.throws(
    () => checkPoolEntries([...stored, entry("never-existed")], known, stored),
    /Unknown profile/,
  );
  assert.throws(
    () => checkPoolEntries([entry("a"), { ...stale, enabled: true }], known, stored),
    /Unknown profile/,
    "re-enabling a stale entry is a change",
  );
  assert.throws(
    () => checkPoolEntries([entry("a"), entry("a")], known, stored),
    /Duplicate pool profile/,
  );
  assert.throws(() => checkPoolEntries([entry("b", "profile:x")], known, stored), /reserved/);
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
