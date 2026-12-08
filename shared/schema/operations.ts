import { z } from "zod";
import { gitBranchNameSchema } from "./briefs";
import { capabilityLevelSchema } from "./settings";
import { parseHoldUntil } from "./task-holds";
import { identitySourceSchema } from "../host-kind";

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
