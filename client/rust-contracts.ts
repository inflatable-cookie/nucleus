import { laneRunwaySchema } from "../shared/schema/lanes";
import { z } from "zod";
import { defineRpc } from "../shared/rpc";
import { uiStateSchema } from "../shared/schema/state";
import { decisionViewSchema } from "../shared/schema/decisions";
import {
  checkinChoiceSchema,
  sequenceAuthorizationActionSchema,
} from "../shared/schema/lane-sequences";

/**
 * Board contracts only the Rust engine answers (Spec 070 ruling 8).
 * They stay out of the service RPC catalogue; the board runs only on the Rust
 * engine, so its screens show these controls directly.
 */

export const rustPlanningProjects = defineRpc({
  name: "rust.planning-projects",
  input: z.object({}).strict(),
  output: uiStateSchema.pick({
    projects: true,
    canEditSettings: true,
    repositoryBadges: true,
  }),
});

/** Ruling 8: an archived project takes no new work. */
export const rustProjectArchive = defineRpc({
  name: "rust.project.archive",
  input: z
    .object({ project: z.string().min(1), archived: z.boolean() })
    .strict(),
  output: z.object({ ok: z.literal(true) }).strict(),
});

export const rustProfileUsage = defineRpc({
  name: "rust.profile-usage",
  input: z.object({}).strict(),
  output: uiStateSchema.pick({
    availability: true,
    assignments: true,
    recentAssignments: true,
    recentAssignmentSample: true,
    recentAssignmentRoles: true,
  }),
});
export const RUST_PROFILE_USAGE_KEY = [
  "nucleus",
  "rust-profile-usage",
] as const;

export const rustLaneSequenceAuthorization = defineRpc({
  name: "rust.lane-sequence.authorization",
  input: z
    .object({
      project: z.string(),
      key: z.string(),
      action: sequenceAuthorizationActionSchema,
    })
    .strict(),
  output: z.object({ revision: z.number().int().positive() }).strict(),
});

export const rustLaneRunwayResume = defineRpc({
  name: "rust.lane-runway.resume",
  input: z
    .object({ project: z.string(), key: z.string(), gateId: z.string().min(1) })
    .strict(),
  output: z.object({ ok: z.literal(true) }).strict(),
});

export const rustLaneRunwayRead = defineRpc({
  name: "rust.lane-runway.read",
  input: z.object({ project: z.string(), key: z.string() }).strict(),
  output: laneRunwaySchema.omit({ tasks: true }).extend({
    state: z.enum([
      "none",
      "ready",
      "running",
      "waiting_at_gate",
      "paused",
      "drained",
    ]),
  }),
});
