import { z } from "zod";

/**
 * The ordinal scales a task and a pool entry are rated on, and the levels the
 * operator's usage slider sets. Each is one list: a scale nobody re-types.
 */

/**
 * The five-level ordinal scale a task's `complexity` uses (a profile's
 * capability is the four brackets below). Unset stays neutral: selection never
 * infers a rating from a model name or notes (Tom 2026-10-12).
 */
export const capabilityLevels = ["very_low", "low", "medium", "high", "very_high"] as const;

export const capabilityLevelSchema = z.enum(capabilityLevels);

/**
 * A pool entry's rotation weight (Spec 053, Tom 2026-11-21, steeper stops Tom
 * 2026-11-22): five named stops with Default at the centre. Each stop sets the
 * profile's relative rotation share (50%, 75%, 100%, 150%, 200% of Default).
 */
export const profileWeightLevels = ["fewest", "fewer", "default", "more", "most"] as const;

export const profileWeightSchema = z.enum(profileWeightLevels);

export type ProfileWeight = z.infer<typeof profileWeightSchema>;

/**
 * A pool entry's capability bracket (Spec 052, Tom 2026-11-19): four brackets.
 * A Frontier profile is request-only below Extra high.
 */
export const profileCapabilityLevels = ["mechanical", "worker", "heavyweight", "frontier"] as const;

export type ProfileCapability = (typeof profileCapabilityLevels)[number];

export const profileCapabilitySchema = z.enum(profileCapabilityLevels);

/**
 * Spec 052: the operator's overall usage level, a five-stop slider (Tom,
 * 2026-11-17). `normal` is the default.
 */
export const usageLevels = ["low", "normal", "high", "extra_high", "maximum"] as const;

export const usageLevelSchema = z.enum(usageLevels);

export type UsageLevel = z.infer<typeof usageLevelSchema>;
