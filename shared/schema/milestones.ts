import { z } from "zod";

/** Board-facing fields from the milestone HTTP projection. */
export const milestoneSchema = z
  .object({
    projectId: z.string(),
    id: z.string(),
    revision: z.number(),
    title: z.string(),
    scope: z.string(),
    targetKind: z.enum(["milestone_qa", "release"]),
    status: z.enum(["open", "qa", "ready", "settled", "cancelled"]),
    qaTaskId: z.string().optional(),
    members: z.array(
      z
        .object({
          laneKey: z.string(),
          state: z.enum(["active", "ended"]),
          laneStatus: z.enum(["open", "done", "dropped"]).optional(),
          complete: z.boolean(),
          endedReason: z.enum(["removed", "settled", "cancelled"]).optional(),
        })
        .passthrough(),
    ),
  })
  .passthrough();
export type Milestone = z.infer<typeof milestoneSchema>;
