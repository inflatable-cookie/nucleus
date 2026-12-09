import { availabilityMarkSchema } from "../shared/schema/state";
import {
  capacityAuthorityStateSchema,
  capacityBounds,
  capacitySchema,
} from "../shared/schema/settings/capacity";
import { profileWeightSchema } from "../shared/schema/settings/capability";
import { test } from "node:test";
import assert from "node:assert/strict";

/**
 * Boundaries of the live `shared/schema` owners: the derived cost scale, the one
 * capacity-limit catalogue and the board's own availability record.
 * Each assertion is about the owner's answer, not about its source text.
 */

void test("the rotation weight is five named stops with Default at the centre", () => {
  assert.deepEqual(profileWeightSchema.options, ["fewest", "fewer", "default", "more", "most"]);
  assert.equal(
    profileWeightSchema.options[Math.floor(profileWeightSchema.options.length / 2)],
    "default",
  );
});

void test("the capacity catalogue is the only place a limit is bounded and defaulted", () => {
  assert.deepEqual(capacitySchema.parse({ revision: "v1", projectLimit: 3 }), {
    revision: "v1",
    projectLimit: 3,
  });
  assert.throws(() => capacitySchema.parse({ revision: "v1" }));
  assert.throws(() => capacitySchema.parse({ revision: "v1", heavySlots: 2 ** 32 }));
  assert.throws(() => capacitySchema.parse({ revision: "v1", globalLimit: 2 }));
  // The bounds catalogue is the single owner for limits and fallbacks.
  assert.deepEqual(capacityBounds.hostCallLimit, { min: 1, max: 32, fallback: 6 });
  assert.throws(() =>
    capacitySchema.parse({
      globalLimit: 1,
      projectLimit: 1,
      hostCallLimit: capacityBounds.hostCallLimit.max + 1,
    }),
  );
  // A settings write is the whole state: every bounded limit is required, not patched.
  assert.throws(() =>
    capacityAuthorityStateSchema.parse({
      revision: "v1",
      effective: { globalLimit: 1, projectLimit: 1, heavySlots: 1, totalSlots: 1 },
    }),
  );
  const parsed = capacityAuthorityStateSchema.parse({
    revision: "v1",
    effective: Object.fromEntries([
      ["globalLimit", 1],
      ["projectLimit", 1],
      ["heavySlots", 1],
      ["totalSlots", 1],
      ...Object.entries(capacityBounds).map(([field, bound]) => [field, bound.fallback]),
      ["operatorDefaultHostKind", "paseo"],
    ]),
  });
  assert.equal(parsed.effective.hostCallLimit, capacityBounds.hostCallLimit.fallback);
});

void test("availability keeps its set-payload tolerance", () => {
  // Availability's own contract ignores extra keys from older callers.
  assert.deepEqual(
    availabilityMarkSchema.parse({
      group: "g",
      unavailable: false,
      reason: "",
      retryAt: null,
      extra: true,
    }),
    { group: "g", unavailable: false, reason: "", retryAt: null },
  );
});
