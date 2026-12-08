import { z } from "zod";
import { LANE_KEY_PATTERN } from "../lanes";

/** Spec 019: a lane key is the engine’s case-sensitive identifier within its project. */
export const laneKeySchema = z.string().regex(LANE_KEY_PATTERN).min(1).max(128);

/** Spec 019 revision: a task belongs to zero or more lanes, in the order given, with no duplicates. */
export const laneKeyListSchema = z
  .array(laneKeySchema)
  .refine((keys) => new Set(keys).size === keys.length, "Duplicate lane key");
