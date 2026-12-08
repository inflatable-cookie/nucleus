import { availabilitySchema, eventSchema } from "../shared/schema/state";
import {
  capacityAuthorityValuesSchema,
  capacityBounds,
  capacitySchema,
  capacityStateFields,
  DEFAULT_HOST_CALL_LIMIT,
  MAX_HOST_CALL_LIMIT,
} from "../shared/schema/settings/capacity";
import { profileWeightSchema } from "../shared/schema/settings/capability";
import { test } from "node:test";
import assert from "node:assert/strict";

/**
 * Boundaries of the live `shared/schema` owners: the derived cost scale, the one
 * capacity-limit catalogue and the board's own event and availability records.
 * Each assertion is about the owner's answer, not about its source text.
 */

test("the rotation weight is five named stops with Default at the centre", () => {
  assert.deepEqual(profileWeightSchema.options, ["fewest", "fewer", "default", "more", "most"]);
  assert.equal(
    profileWeightSchema.options[Math.floor(profileWeightSchema.options.length / 2)],
    "default",
  );
});

test("the capacity catalogue is the only place a limit is bounded and defaulted", () => {
  assert.deepEqual(capacitySchema.parse({ revision: "v1", projectLimit: 3 }), {
    revision: "v1",
    projectLimit: 3,
  });
  assert.throws(() => capacitySchema.parse({ revision: "v1" }));
  assert.throws(() => capacitySchema.parse({ revision: "v1", heavySlots: 2 ** 32 }));
  assert.throws(() => capacitySchema.parse({ revision: "v1", globalLimit: 2 }));
  // An absent field keeps the catalogue's default, and the bound is the catalogue's.
  assert.equal(capacityStateFields.hostCallLimit.parse(undefined), DEFAULT_HOST_CALL_LIMIT);
  assert.equal(capacityStateFields.hostCallLimit.parse(MAX_HOST_CALL_LIMIT), MAX_HOST_CALL_LIMIT);
  assert.throws(() =>
    capacitySchema.parse({
      globalLimit: 1,
      projectLimit: 1,
      hostCallLimit: capacityBounds.hostCallLimit.max + 1,
    }),
  );
  // A settings write is the whole state: every bounded limit is required, not patched.
  assert.throws(() => capacityAuthorityValuesSchema.parse({ globalLimit: 1, projectLimit: 1 }));
  const whole = capacityAuthorityValuesSchema.parse(
    Object.fromEntries([
      ["globalLimit", 1],
      ["projectLimit", 1],
      ...Object.entries(capacityBounds).map(([field, bound]) => [field, bound.fallback]),
      ["operatorDefaultHostKind", "paseo"],
    ]),
  );
});

test("the board event record refuses a field the contract does not declare, and availability keeps its set-payload tolerance", () => {
  assert.deepEqual(
    eventSchema.parse({
      id: 1,
      taskId: "task",
      at: "now",
      kind: "note",
      detail: "text",
    }),
    { id: 1, taskId: "task", at: "now", kind: "note", detail: "text" },
  );
  assert.throws(() =>
    eventSchema.parse({
      id: 1,
      taskId: "task",
      at: "now",
      kind: "note",
      detail: "text",
      extra: true,
    }),
  );
  // Availability's own contract is the opposite: an older caller's extra key is ignored.
  assert.deepEqual(
    availabilitySchema.parse({
      group: "g",
      unavailable: false,
      reason: "",
      retryAt: null,
      extra: true,
    }),
    { group: "g", unavailable: false, reason: "", retryAt: null },
  );
});
