import { z } from "zod";

/** Board-facing fields from the milestone HTTP projection. */
export const milestoneBarrierSchema = z
  .object({
    attempt: z.number(),
    state: z.enum(["running", "closed", "retired"]),
    phase: z.enum(["qa", "check_in"]),
    pinSha: z.string().optional(),
    qaTaskId: z.string().optional(),
    qaTaskReference: z.string().optional(),
    qaTaskPhase: z.string().optional(),
    verdict: z.enum(["pass", "fail", "incomplete"]).optional(),
    cause: z.string().optional(),
    retiredCause: z.string().optional(),
    qaResult: z
      .object({
        verdict: z.enum(["pass", "fail", "incomplete"]),
        faults: z.array(z.string()).optional(),
        nextAction: z.string().optional(),
      })
      .passthrough()
      .optional(),
  })
  .passthrough();
export const milestoneSchema = z
  .object({
    projectId: z.string(),
    id: z.string(),
    revision: z.number(),
    title: z.string(),
    scope: z.string(),
    targetKind: z.enum(["milestone_qa", "release", "checkpoint"]),
    status: z.enum([
      "draft",
      "open",
      "qa",
      "qa_failed",
      "check_in",
      "settled",
      "cancelled",
    ]),
    waitingState: z
      .enum([
        "open_members",
        "qa_admission",
        "qa_running",
        "qa_report_ready",
        "qa_failed",
        "operator_conversation",
      ])
      .optional(),
    currentBarrier: milestoneBarrierSchema.optional(),
    members: z.array(
      z
        .object({
          laneKey: z.string(),
          state: z.enum(["active", "ended"]),
          laneStatus: z.enum(["open", "done", "dropped"]).optional(),
        })
        .passthrough(),
    ),
  })
  .passthrough();
export type Milestone = z.infer<typeof milestoneSchema>;
