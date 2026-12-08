import { z } from "zod";
import { gitBranchNameSchema } from "./briefs";
import { capabilityLevelSchema } from "./settings";
import { identitySourceSchema } from "../host-kind";

/** Spec 046: what ends a self-lifting hold. `task` waits for a task to finish; `time` waits for an offset timestamp. */
const promotionHoldUntilSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("task"), taskId: z.string().uuid() }).strict(),
  z
    .object({
      kind: z.literal("time"),
      at: z.string().datetime({ offset: true }),
    })
    .strict(),
]);

/**
 * Spec 046: read the promotion hold's `until` string, which is either a task ID or
 * an offset timestamp. Anything else returns null so the input schema refuses it.
 */
function parseHoldUntil(raw: string): z.infer<typeof promotionHoldUntilSchema> | null {
  const value = raw.trim();
  if (/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value))
    return { kind: "task", taskId: value };
  const at = z.string().datetime({ offset: true }).safeParse(value);
  return at.success ? { kind: "time", at: new Date(value).toISOString() } : null;
}

/** Input shared by the remaining lead promotion contracts. */
export const sourcePromotionInputSchema = z
  .object({
    hostId: z.string().trim().min(1).max(240).optional(),
    id: z.string().min(1),
    repository: z.string().optional(),
    agent: z.string().trim().min(1).optional(),
    baseBranch: gitBranchNameSchema.optional(),
    note: z.string().trim().default(""),
    board: z.boolean().default(false),
    hold: z
      .object({
        reason: z.string().trim().min(1).max(4000),
        until: z.string().trim().min(1).max(200).optional(),
      })
      .strict()
      .optional(),
    /** Spec 053: a papercut's generated brief takes its complexity from here; a lead names it in its own brief. */
    complexity: capabilityLevelSchema.optional(),
    /** The promoting caller's own identity source; see `submissionSchema.originIdentity`. */
    identitySource: identitySourceSchema.optional(),
  })
  .strict()
  .superRefine((input, ctx) => {
    if (input.hold?.until !== undefined && !parseHoldUntil(input.hold.until))
      ctx.addIssue({
        code: "custom",
        path: ["hold", "until"],
        message: "A promotion hold's until must be a task ID or an offset timestamp",
      });
  });
