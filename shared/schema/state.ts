import { z } from "zod";
import { projectSchema } from "./projects";
import { projectActivitySchema } from "../project-activity";
import {
  capacityStateFields,
  poolSchema,
  profileSchema,
  projectDispatchLimitOverridesSchema,
  usageViewSchema,
} from "./settings";
import { backupHealthSchema } from "./backup";
import { laneViewSchema } from "./lanes";
import { projectBadgeMapSchema, repositoryBadgeMapSchema } from "../t3/project-badge";

export const eventSchema = z
  .object({
    id: z.number(),
    taskId: z.string(),
    at: z.string(),
    kind: z.string(),
    detail: z.string(),
  })
  .strict();

/** A subscription group's availability. A set/reset payload keeps its historical tolerance: unknown keys are stripped (contract, see `availabilityMarkSchema`). */
export const availabilitySchema = z.object({
  resetUnknown: z.literal(true).optional(),
  group: z.string(),
  unavailable: z.boolean(),
  reason: z.string(),
  retryAt: z.string().nullable(),
});

/**
 * The assignment roles the Profiles usage view separates (nucleus#1502). Spec 070
 * ruling 1 retired the coordinator role, and the engine keeps no coordinator window.
 */
const ASSIGNMENT_ROLES = ["worker", "reviewer"] as const;
export type AssignmentRole = (typeof ASSIGNMENT_ROLES)[number];

/** One role's rolling window: its charged profiles (`profile:<id>` keys) and the window's size. */
const roleAssignmentUsageSchema = z.object({
  counts: z.record(z.string(), z.number()),
  sample: z.number().int().nonnegative(),
});

const stateSchema = z.object({
  canEditSettings: z.boolean().optional(),
  prStates: z.record(z.string(), z.enum(["OPEN", "CLOSED", "MERGED"])).default({}),
  connected: z.boolean(),
  hostId: z.string(),
  paused: z.boolean(),
  dispatchHeld: z.boolean().default(false),
  drained: z.boolean().default(false),
  error: z.string(),
  quiet: z.boolean(),
  activeWorkers: z.number(),
  unsettled: z.number(),
  /** Queue #650: live threads the operator stopped while paused and still waiting to resume, and threads resumed since the last stop action. */
  stoppedThreads: z.number().int().nonnegative().default(0),
  resumedThreads: z.number().int().nonnegative().default(0),
  occupiedSlots: z.number().int().nonnegative().optional(),
  globalLimit: z.number(),
  projectLimit: z.number(),
  usage: usageViewSchema.default({
    level: "normal",
    setLevel: "normal",
    until: null,
    expired: false,
  }),
  // The dispatch and timing limits are zero-owner duplicates if this schema
  // re-bounds them: the group comes from the limits catalogue in
  // `shared/schema/settings/capacity.ts`, defaults included.
  projectLimitOverrides: projectDispatchLimitOverridesSchema.default({}),
  projectCapacities: z
    .array(
      z
        .object({
          projectKey: z.string(),
          projectName: z.string(),
          occupiedSlots: z.number().int().nonnegative(),
          slotLimit: z.number().int().nonnegative(),
          inFlightTasks: z.number().int().nonnegative(),
          inFlightLimit: z.number().int().nonnegative(),
        })
        .strict(),
    )
    .default([]),
  ...capacityStateFields,
  // Spec 028: snapshot health rides the board, so the stale warning on a Settings tab
  // is not a `backup.list` poll of its own.
  backup: backupHealthSchema.default({
    newestSnapshotAt: null,
    localError: null,
  }),
  profiles: z.array(profileSchema),
  pool: z.array(poolSchema),
  effectiveProfileGroups: z.record(z.string(), z.string()).optional(),
  availability: z.array(availabilitySchema),
  assignments: z.record(z.string(), z.number()),
  recentAssignments: z.record(z.string(), z.number()),
  // nucleus#1502: the size of the All window behind `recentAssignments` (its
  // real sample, below 50 while history is short), and each role's own window.
  recentAssignmentSample: z.number().int().nonnegative().default(0),
  recentAssignmentRoles: z
    .object({
      worker: roleAssignmentUsageSchema,
      reviewer: roleAssignmentUsageSchema,
    })
    .default({
      worker: { counts: {}, sample: 0 },
      reviewer: { counts: {}, sample: 0 },
    }),
});

export const uiStateSchema = stateSchema.extend({
  projectBadges: projectBadgeMapSchema.optional(),
  repositoryBadges: repositoryBadgeMapSchema.optional(),
  queuedCounts: z
    .array(
      z.object({
        repoPath: z.string(),
        count: z.number().int().nonnegative(),
      }),
    )
    .default([]),
  lanes: z.array(laneViewSchema).default([]),
  projects: z.array(projectSchema).default([]),
  projectActivity: z.array(projectActivitySchema).default([]),
});

export type UiQueueState = z.infer<typeof uiStateSchema>;

/**
 * Bounded unchanged-board acknowledgement (Contract 007): when the caller sends
 * its last observed store revision and nothing changed, the service answers
 * with global counters only instead of another complete projection.
 */
const boardAckSchema = z
  .object({
    unchanged: z.literal(true),
    revision: z.number().int().nonnegative(),
    connected: z.boolean(),
    paused: z.boolean(),
    dispatchHeld: z.boolean().default(false),
    drained: z.boolean().default(false),
    quiet: z.boolean(),
    activeWorkers: z.number(),
    unsettled: z.number(),
    error: z.string(),
    occupiedSlots: z.number().int().nonnegative().optional(),
    stoppedThreads: z.number().int().nonnegative(),
    resumedThreads: z.number().int().nonnegative(),
  })
  .strict();

export type UnchangedBoard = z.infer<typeof boardAckSchema>;

/** The bounded acknowledgement, told apart from a full projection by its `unchanged` mark. */
export function isUnchangedBoard(value: unknown): value is UnchangedBoard {
  return (
    typeof value === "object" && value !== null && "unchanged" in value && value.unchanged === true
  );
}

/**
 * Per-domain read keys for the board's planning lists (task 1030). Each moves only when its
 * own records are written, and every such write also advances the board revision, so a full
 * projection always carries the current values and the bounded acknowledgement needs none.
 */
const planningRevisionsSchema = z
  .object({
    leads: z.number().int().nonnegative(),
    decisions: z.number().int().nonnegative(),
    plans: z.number().int().nonnegative(),
  })
  .strict();
export type PlanningRevisions = z.infer<typeof planningRevisionsSchema>;
/** The native board reads this: a full compact projection (with revision) or a bounded acknowledgement. */
export const uiBoardSchema = z.union([
  uiStateSchema.extend({
    revision: z.number().int().nonnegative(),
    planning: planningRevisionsSchema.optional(),
  }),
  boardAckSchema,
]);

export type UiBoard = z.infer<typeof uiBoardSchema>;

/**
 * A mark/reset payload keeps its historical shape: unknown keys are still
 * ignored, so older callers are unaffected. Only carrying an `action` key makes
 * it ambiguous with the removal payload, and that is refused.
 */
export const availabilityMarkSchema = availabilitySchema.extend({
  action: z.undefined().optional(),
});
