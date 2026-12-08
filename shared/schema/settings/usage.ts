import { z } from "zod";
import { usageLevelSchema } from "./capability";

/**
 * Spec 052: the view the board shows for the operator's usage setting.
 */
export const usageViewSchema = z
  .object({
    level: usageLevelSchema,
    setLevel: usageLevelSchema,
    until: z.string().nullable(),
    expired: z.boolean(),
  })
  .strict();
