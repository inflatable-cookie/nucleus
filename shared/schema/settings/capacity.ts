import { z } from "zod";

/**
 * The dispatch limits Settings edits: the slot counts and the per-project limit the
 * engine's Dispatch domain holds. The write shape and the board state that shows
 * them take their bounds from here, so a limit cannot be bounded differently in two
 * places. Host-call, thread-retention and default-host settings are not engine
 * settings and have no field here.
 */

/** Host-local dispatch limit overrides, indexed by Queue project key. */
export const projectDispatchLimitOverridesSchema = z.record(
  z.string().min(1),
  z.number().int().min(0).max(64),
);

/** The model that starts a planner in a T3 project with no default model. */
export const plannerModelSchema = z
  .object({
    provider: z.string().min(1),
    model: z.string().min(1).max(240),
    effort: z.string().min(1).nullable(),
  })
  .strict();
export type PlannerModel = z.infer<typeof plannerModelSchema>;

/** Rust Dispatch uses a u32 for each slot count. */
export const MAX_GLOBAL_SLOTS = 0xffff_ffff;
const globalSlots = z.number().int().min(1).max(MAX_GLOBAL_SLOTS);
const heavySlots = z.number().int().min(0).max(MAX_GLOBAL_SLOTS);
/** A project's slot limit, the only per-project dispatch limit Settings writes. */
const projectLimit = z.number().int().min(1).max(32);
const slotPatch = z
  .object({
    revision: z.string().min(1),
    heavySlots: heavySlots.optional(),
    totalSlots: globalSlots.optional(),
    projectLimit: projectLimit.optional(),
    plannerModel: plannerModelSchema.optional(),
  })
  .strict()
  .refine(
    (patch) =>
      Object.entries(patch).some(([key, value]) => key !== "revision" && value !== undefined),
    "Choose a dispatch limit to change",
  );

export const capacitySchema = slotPatch;
export type CapacityInput = z.infer<typeof capacitySchema>;

/**
 * Settings-only capacity writes (service-boundary contract, "Settings-only
 * capacity writes"): the whole capacity state one write carries. An applied change
 * is recorded as a whole before-and-after state, never as a patch.
 */
const capacityAuthorityValuesSchema = z
  .object({
    globalLimit: globalSlots,
    projectLimit,
  })
  .strict();

export type CapacityAuthorityValues = z.infer<typeof capacityAuthorityValuesSchema>;

/**
 * `queue.capacity-state` is the operator's read of the Settings-only boundary: the
 * values every live reader sees. It takes no input and invents nothing: it reports
 * what the store holds.
 */
export const capacityAuthorityStateSchema = z
  .object({
    effective: capacityAuthorityValuesSchema.extend({
      heavySlots,
      totalSlots: globalSlots,
    }),
    revision: z.string().min(1),
    plannerModel: plannerModelSchema.optional(),
  })
  .strict();

export type CapacityAuthorityState = z.infer<typeof capacityAuthorityStateSchema>;
