import { z } from "zod";

export const checkinChoiceSchema = z.enum(["continue", "redirect", "pause"]);
export type CheckinChoice = z.infer<typeof checkinChoiceSchema>;

export const checkinChoiceLabels: Record<CheckinChoice, string> = {
  continue: "Continue",
  redirect: "Redirect",
  pause: "Pause",
};

export const checkinDecisionSchema = z
  .object({
    id: z.string(),
    lane: z.string(),
    revision: z.number().int().positive(),
    kind: z.enum(["checkpoint", "material_drift"]),
    summary: z.string().nullable(),
    recommendation: checkinChoiceSchema.nullable(),
  })
  .strict();

export const sequenceTaskSchema = z.object({
  reference: z.string(),
  phase: z.enum([
    "queued",
    "working",
    "report_ready",
    "blocked",
    "error",
    "reviewing",
    "merging",
    "closing",
    "done",
    "cancelled",
  ]),
});

const peerTargetProgressSchema = z.object({
  state: z.string(),
  taskId: z.string().nullable(),
  taskReference: z.string().nullable(),
  reason: z.string().nullable(),
});

const peerTargetSchema = z.discriminatedUnion("type", [
  z.object({
    type: z.literal("task"),
    projectId: z.string(),
    taskId: z.string(),
    progress: peerTargetProgressSchema,
  }),
  z.object({
    type: z.literal("lead"),
    projectId: z.string(),
    leadId: z.string(),
    progress: peerTargetProgressSchema,
  }),
]);
export type PeerTarget = z.infer<typeof peerTargetSchema>;

export const laneSequenceSchema = z.object({
  revision: z.number().int().positive(),
  status: z.enum([
    "empty",
    "complete",
    "pending",
    "active",
    "halted",
    "reached",
  ]),
  barrier: z.string().nullable(),
  steps: z.array(
    z.object({
      id: z.string(),
      type: z.enum(["stage", "checkpoint"]),
      title: z.string(),
      instructions: z.string(),
      status: z.enum(["pending", "active", "halted", "reached", "done"]),
      kind: z.string().nullish(),
      targets: z.array(peerTargetSchema).optional(),
      leads: z.array(
        z.object({ leadId: z.string(), taskId: z.string().nullish() }),
      ),
    }),
  ),
  authorization: z
    .object({
      id: z.string(),
      revision: z.number().int(),
      state: z.enum(["active", "revoked", "superseded"]),
      startStepId: z.string(),
      endStepId: z.string().nullable(),
    })
    .nullable(),
  handoff: z
    .object({ id: z.string(), recommendation: checkinChoiceSchema.nullable() })
    .nullable(),
  materialDriftWakeupId: z.string().nullable(),
  driftPaused: z.boolean(),
  redirectPending: z.boolean(),
  tasks: z.record(z.string(), sequenceTaskSchema),
});
export type LaneSequence = z.infer<typeof laneSequenceSchema>;

export const sequenceAuthorizationActionSchema = z.discriminatedUnion("kind", [
  z
    .object({
      kind: z.literal("authorize"),
      revision: z.number().int().positive(),
      startStepId: z.string(),
      driftWakeupId: z.string().nullable(),
    })
    .strict(),
  z
    .object({
      kind: z.literal("revoke"),
      revision: z.number().int().positive(),
      authorizationId: z.string(),
    })
    .strict(),
]);
export type SequenceAuthorizationAction = z.infer<
  typeof sequenceAuthorizationActionSchema
>;
