import { z } from "zod";
import { profileCapabilitySchema, profileWeightSchema } from "./capability";

/**
 * The pool: the profiles the operator enabled and the host catalog makes
 * available, each with its capability and rotation weight. A profile is
 * decoded strictly: a host or store row that carries a field the contract does
 * not declare is refused rather than silently dropped.
 */

export const profileSchema = z
  .object({
    id: z.string(),
    name: z.string(),
    provider: z.string(),
    model: z.string(),
    modeId: z.string().optional(),
    thinkingOptionId: z.string().optional(),
    featureValues: z.record(z.string(), z.unknown()).optional(),
    notes: z.string(),
    available: z.boolean(),
    problem: z.string(),
    supportedThinking: z.array(z.string()),
    /** The fields this host's table spells differently from the canonical profile (task 1158). */
    translated: z.array(z.string()).optional(),
  })
  .strict();

export type Profile = z.infer<typeof profileSchema>;

export const poolSchema = z
  .object({
    profileId: z.string(),
    enabled: z.boolean(),
    group: z.string().min(1).max(100),
    /** The profile capability bracket (mechanical..frontier) used to satisfy task demand. */
    capability: profileCapabilitySchema.nullable().optional(),
    /** The five-stop rotation weight; Default is the centre (Spec 053). */
    weight: profileWeightSchema,
  })
  .strict();

export type PoolEntry = z.infer<typeof poolSchema>;
