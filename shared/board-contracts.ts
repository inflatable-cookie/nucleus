import { z, type ZodType } from "zod";
import { briefDigestSchema, laneDocumentEditText } from "./schema/briefs";
import { projectDispatchLimitSchema } from "./schema/capacity";
import { decisionStateFilterSchema, decisionViewSchema } from "./schema/decisions";
import { storedHostCatalogSchema } from "./host";
import { hostKindSchema } from "./host-kind";
import {
  laneAddressSchema,
  laneDocumentVersionSchema,
  laneSchema,
  laneStatusInputSchema,
} from "./schema/lanes";
import { boardLeadLinkSchema, boardLeadSchema } from "./schema/leads";
import { planEntriesSchema, planningPlanSnapshotSchema, projectPlanSchema } from "./schema/plans";
import {
  projectManageInputSchema,
  projectManagementPreviewSchema,
  projectMergeInputSchema,
  projectMergeOutputSchema,
} from "./schema/project-management";
import {
  nucleusProfileInputSchema,
  nucleusProfileSchema,
  nucleusProfileUpdateSchema,
} from "./profiles";
import { projectSettingsSchema } from "./schema/project-settings";
import {
  projectSchema,
  projectSetPlannerInputSchema,
  projectTombstoneSchema,
  projectUpsertInputSchema,
} from "./schema/projects";
import { usageLevelSchema } from "./schema/settings/capability";
import { capabilityLevelSchema } from "./schema/settings/capability";
import { capacityAuthorityStateSchema, capacitySchema } from "./schema/settings/capacity";
import { poolSchema } from "./schema/settings/pool";
import { usageViewSchema } from "./schema/settings/usage";
import { availabilityMarkSchema, uiBoardSchema } from "./schema/state";
import { workStorageInputSchema, workStorageStateSchema } from "./schema/work-storage";

/**
 * Contracts used by the board. The schemas stay owned by the shared domain
 * modules (`./schema/*`); this file owns the RPC names that wrap them for the
 * Rust adapter (Spec 070 ruling 8). Only methods with an adapter handler live
 * here: `queue.pool`, `host.remove` and `project.get` had none and were
 * retired with the `shared/rpc/` directory (nucleus#2021).
 */
export interface RpcContract<Input extends ZodType = ZodType, Output extends ZodType = ZodType> {
  name: string;
  input: Input;
  output: Output;
}

/** Names one RPC. Identity at runtime; it keeps shared code free of any host package. */
export function defineRpc<Input extends ZodType, Output extends ZodType>(
  definition: RpcContract<Input, Output>,
): RpcContract<Input, Output> {
  return definition;
}

export const uiSnapshot = defineRpc({
  name: "queue.ui-snapshot",
  input: z.object({ revision: z.number().int().nonnegative().optional() }).strict(),
  output: uiBoardSchema,
});

export const leadBoard = defineRpc({
  name: "lead.board",
  input: z.object({}).strict(),
  output: z
    .object({
      cards: z.array(boardLeadSchema),
      links: z.array(boardLeadLinkSchema),
      activity: z
        .array(
          z.object({
            project: z.string(),
            id: z.string(),
            at: z.string().nullable(),
            taskIds: z.array(z.string()),
          }),
        )
        .optional(),
    })
    .strict(),
});

export const laneStatus = defineRpc({
  name: "lane.status",
  input: laneStatusInputSchema,
  output: laneSchema,
});

export const laneDocumentGet = defineRpc({
  name: "lane.document.get",
  input: laneAddressSchema.extend({ version: z.number().int().positive().optional() }),
  output: laneDocumentVersionSchema.nullable(),
});

/** `version` is the latest version the edit was written against; 0 for a lane without a document. */
export const laneDocumentEdit = defineRpc({
  name: "lane.document.edit",
  input: laneAddressSchema.extend({
    version: z.number().int().nonnegative(),
    digest: briefDigestSchema.optional(),
    text: laneDocumentEditText,
    author: z.string().min(1),
  }),
  output: laneDocumentVersionSchema,
});

export const planGet = defineRpc({
  name: "plan.get",
  input: z
    .object({
      project: z.string().min(1).optional(),
      repository: z.string().min(1).optional(),
      version: z.number().int().positive().optional(),
    })
    .strict()
    .refine(
      (input) => Boolean(input.project) !== Boolean(input.repository),
      "Provide project or repository",
    ),
  output: projectPlanSchema,
});

/** Every project's current plan in one response, so the board and Planning tab never fan out one request per project. */
export const plans = defineRpc({
  name: "queue.plans",
  input: z.object({}).strict(),
  output: z.array(planningPlanSnapshotSchema),
});

export const planSet = defineRpc({
  name: "plan.set",
  input: z
    .object({
      project: z.string().min(1).optional(),
      repository: z.string().min(1).optional(),
      version: z.number().int().nonnegative(),
      entries: planEntriesSchema,
      author: z.string().min(1),
      idle: z.string().trim().min(1).max(300).optional(),
    })
    .strict()
    .refine(
      (input) => Boolean(input.project) !== Boolean(input.repository),
      "Provide project or repository",
    )
    .refine(
      (input) =>
        !input.idle ||
        !input.entries.some((entry) => entry.horizon === "now" || entry.horizon === "next"),
      {
        path: ["idle"],
        message: "An idle plan has no now or next lane; move them to later or drop idle",
      },
    ),
  output: projectPlanSchema,
});

export const projectManagementPreview = defineRpc({
  name: "project.management-preview",
  input: z
    .object({ key: projectSchema.shape.key, target: projectSchema.shape.key.optional() })
    .strict(),
  output: projectManagementPreviewSchema,
});

export const projectManage = defineRpc({
  name: "project.manage-remove",
  input: projectManageInputSchema,
  output: projectTombstoneSchema,
});

export const projectMerge = defineRpc({
  name: "project.merge",
  input: projectMergeInputSchema,
  output: projectMergeOutputSchema,
});

export const projectSettings = defineRpc({
  name: "project.settings",
  input: z.object({ project: z.string().min(1).optional() }).strict(),
  output: projectSettingsSchema,
});

export const projectUpsert = defineRpc({
  name: "project.upsert",
  input: projectUpsertInputSchema,
  output: projectSchema,
});

export const projectSetPlanner = defineRpc({
  name: "project.set-planner",
  input: projectSetPlannerInputSchema,
  output: projectSchema.extend({
    participantTicket: z.string().min(1).optional(),
  }),
});

export const projects = defineRpc({
  name: "projects",
  input: z.object({}).strict(),
  output: z.array(projectSchema),
});

export const decisionGet = defineRpc({
  name: "decision.get",
  input: z.object({ id: z.string().min(1), project: z.string().min(1).optional() }).strict(),
  output: decisionViewSchema,
});

export const decisionList = defineRpc({
  name: "decision.list",
  input: z
    .object({
      status: decisionStateFilterSchema,
      asker: z.string().min(1).optional(),
      project: z.string().min(1).optional(),
      task: z.string().min(1).optional(),
      lead: z.string().min(1).optional(),
      papercut: z.string().min(1).optional(),
    })
    .strict(),
  output: z.array(decisionViewSchema),
});

const answerFields = {
  project: z.string().min(1).optional(),
  id: z.string().min(1),
  version: z.number().int().positive(),
  answeredBy: z.string().min(1).max(240),
  relayed: z.boolean().default(true),
  note: z.string().default(""),
  overtakes: z.array(z.string().min(1).max(160)).max(100).default([]),
};

export const decisionAnswer = defineRpc({
  name: "decision.answer",
  input: z.union([
    z.object({ ...answerFields, optionId: z.string().min(1) }).strict(),
    z
      .object({
        ...answerFields,
        answer: z.string().trim().min(1).max(48000),
        basedOnOptionId: z.string().min(1).optional(),
      })
      .strict(),
  ]),
  output: decisionViewSchema,
});

const itemDisposition = z.enum(["completed", "deprecated"]);

const itemHistoryEntrySchema = z.object({
  actor: z.string(),
  actorLabel: z.string().optional(),
  atMs: z.number().int(),
  action: z.string(),
  note: z.string().nullable(),
  disposition: itemDisposition.nullable(),
  recipient: z.string().nullable().default(null),
  recipientLabel: z.string().nullable().optional(),
  send: z.number().int().nullable().default(null),
});

const itemDetailSchema = z.object({
  id: z.string().min(1),
  kind: z.enum(["lead", "papercut"]),
  projectKey: z.string().min(1),
  projectName: z.string(),
  title: z.string(),
  body: z.string(),
  lanes: z.array(z.string()),
  repositories: z.array(z.object({ origin: z.string(), bound: z.boolean() })),
  author: z.string(),
  authorLabel: z.string().optional(),
  state: z.enum(["open", "parked", "promoted", "dropped"]),
  reason: z.string().nullable(),
  disposition: itemDisposition.nullable(),
  briefComplexity: capabilityLevelSchema.nullable(),
  revisitAt: z.string().nullable(),
  taskId: z.string().nullable(),
  version: z.number().int().positive(),
  createdAtMs: z.number().int().nullable(),
  updatedAtMs: z.number().int().nullable(),
  history: z.array(itemHistoryEntrySchema),
});

export type ItemDetail = z.infer<typeof itemDetailSchema>;
export type ItemHistoryEntry = z.infer<typeof itemHistoryEntrySchema>;

const itemAddress = { id: z.string().min(1), project: z.string().min(1) };

const itemAckSchema = z.object({
  id: z.string().min(1),
  projectKey: z.string().min(1),
});
export type ItemAck = z.infer<typeof itemAckSchema>;

export const itemGet = defineRpc({
  name: "item.get",
  input: z.object({ id: z.string().min(1), project: z.string().min(1).optional() }).strict(),
  output: itemDetailSchema,
});

export const itemEdit = defineRpc({
  name: "item.edit",
  input: z
    .object({
      ...itemAddress,
      version: z.number().int().positive(),
      title: z.string().trim().min(1),
      body: z.string().refine((text) => text.trim().length > 0, "A body is required."),
    })
    .strict(),
  output: itemAckSchema,
});

export const itemPark = defineRpc({
  name: "item.park",
  input: z
    .object({
      ...itemAddress,
      reason: z.string().trim().min(1).max(4000),
      revisitAt: z.string().nullable(),
    })
    .strict(),
  output: itemAckSchema,
});

export const itemDrop = defineRpc({
  name: "item.drop",
  input: z
    .object({
      ...itemAddress,
      disposition: itemDisposition,
      note: z.string().trim().max(4000),
      version: z.number().int().positive(),
    })
    .strict(),
  output: z.boolean(),
});

export const itemReopen = defineRpc({
  name: "item.reopen",
  input: z.object({ ...itemAddress, version: z.number().int().positive() }).strict(),
  output: itemAckSchema,
});

export const itemAssess = defineRpc({
  name: "item.assess",
  input: z.object({ ...itemAddress, version: z.number().int().positive() }).strict(),
  output: itemAckSchema,
});

const closedItemSchema = z.object({
  id: z.string().min(1),
  kind: z.enum(["lead", "papercut"]),
  projectKey: z.string().min(1),
  projectName: z.string(),
  title: z.string(),
  state: z.enum(["promoted", "dropped"]),
  disposition: itemDisposition.nullable(),
  atMs: z.number().int().nullable(),
  /** Nucleus#2031: a promoted item's task, so the board can keep a live dispatched item out of Closed. */
  taskId: z.string().nullable(),
});
export type ClosedItem = z.infer<typeof closedItemSchema>;

export const itemClosed = defineRpc({
  name: "item.closed",
  input: z.object({ kind: z.enum(["lead", "papercut"]) }).strict(),
  output: z.array(closedItemSchema),
});

export const listNucleusProfiles = defineRpc({
  name: "profile.list",
  input: z.object({}).strict(),
  output: z.object({ profiles: z.array(nucleusProfileSchema) }),
});

export const createNucleusProfile = defineRpc({
  name: "profile.create",
  input: nucleusProfileInputSchema,
  output: z.object({ profile: nucleusProfileSchema }),
});

export const updateNucleusProfile = defineRpc({
  name: "profile.update",
  input: nucleusProfileUpdateSchema,
  output: z.object({ profile: nucleusProfileSchema }),
});

export const removeNucleusProfile = defineRpc({
  name: "profile.remove",
  input: z.object({ id: z.string().min(1).max(240) }).strict(),
  output: z.object({ removed: z.boolean() }),
});

export const readProfileVocabulary = defineRpc({
  name: "profile.vocabulary",
  input: z
    .object({ cwd: z.string().min(1).max(4000).optional(), refresh: z.boolean().optional() })
    .strict(),
  output: storedHostCatalogSchema,
});

const profileCompatibilityRowSchema = z
  .object({
    profileId: z.string(),
    hostId: z.string(),
    status: z.enum(["works", "unavailable", "unknown"]),
    reason: z.string(),
    translated: z.array(z.string()),
    launch: z
      .object({
        provider: z.string(),
        model: z.string(),
        modeId: z.string().optional(),
        thinkingOptionId: z.string().optional(),
        featureValues: z.record(z.string(), z.unknown()).optional(),
      })
      .strict()
      .nullable(),
  })
  .strict();
export type ProfileCompatibilityRow = z.infer<typeof profileCompatibilityRowSchema>;

const profileCompatibilityHostSchema = z
  .object({
    hostId: z.string(),
    kind: hostKindSchema,
    label: z.string(),
    online: z.boolean(),
    readAt: z.string().nullable(),
  })
  .strict();
export type ProfileCompatibilityHost = z.infer<typeof profileCompatibilityHostSchema>;

export const readProfileCompatibility = defineRpc({
  name: "profile.compatibility",
  input: z.object({}).strict(),
  output: z
    .object({
      hosts: z.array(profileCompatibilityHostSchema),
      rows: z.array(profileCompatibilityRowSchema),
    })
    .strict(),
});

export const configureProfile = defineRpc({
  name: "queue.profile",
  input: poolSchema.extend({
    groupChanged: z.boolean().optional(),
  }),
  output: z.object({ ok: z.literal(true), entry: poolSchema.optional() }),
});

export const queueControl = defineRpc({
  name: "queue.control",
  input: z
    .object({ paused: z.boolean().optional(), dispatchHeld: z.boolean().optional() })
    .strict()
    .refine(
      (input) => input.paused !== undefined || input.dispatchHeld !== undefined,
      "Provide paused or dispatchHeld",
    ),
  output: z.object({ ok: z.literal(true) }),
});

export const stopThreads = defineRpc({
  name: "queue.stop-threads",
  input: z.object({ caller: z.string().trim().min(1).max(200).optional() }).strict(),
  output: z
    .object({
      ok: z.literal(true),
      stopped: z.array(
        z
          .object({
            taskId: z.string(),
            runId: z.string().nullable(),
            agentId: z.string(),
            role: z.string(),
          })
          .strict(),
      ),
    })
    .strict(),
});

export const availabilityControl = defineRpc({
  name: "queue.availability",
  input: z.union([
    availabilityMarkSchema,
    z.object({ action: z.literal("remove"), group: z.string().trim().min(1) }).strict(),
  ]),
  output: z.object({ ok: z.literal(true) }),
});

export const configureCapacity = defineRpc({
  name: "queue.capacity",
  input: capacitySchema,
  output: z.object({ ok: z.literal(true) }),
});

export const capacityState = defineRpc({
  name: "queue.capacity-state",
  input: z.object({}).strict(),
  output: capacityAuthorityStateSchema,
});

export const configureUsage = defineRpc({
  name: "queue.usage",
  input: z
    .object({
      level: usageLevelSchema,
      until: z.string().datetime({ offset: true }).nullable().optional(),
    })
    .strict(),
  output: usageViewSchema,
});

export const configureProjectDispatchLimit = defineRpc({
  name: "queue.project-dispatch-limit",
  input: projectDispatchLimitSchema,
  output: z.object({ ok: z.literal(true) }),
});

/** Settings → Hosts: one status card for the engine's one host (Spec 070 ruling 5). */
const hostViewSchema = z
  .object({
    id: z.string(),
    label: z.string(),
    /** The running connection's endpoint. */
    endpoint: z.string(),
    /** Startup override saved for the next start, or null when this host has none. Omitted when startup settings are not reported. */
    savedEndpoint: z.string().nullable().optional(),
    state: z.enum(["online", "offline", "unknown"]),
  })
  .strict();
export type HostView = z.infer<typeof hostViewSchema>;

export const hostList = defineRpc({
  name: "host.list",
  input: z.object({}).strict(),
  output: z.object({ hosts: z.array(hostViewSchema) }).strict(),
});

export const workStorage = defineRpc({
  name: "queue.work-storage",
  input: z.object({}).strict(),
  output: workStorageStateSchema,
});

export const saveWorkStorage = defineRpc({
  name: "queue.work-storage.set",
  input: workStorageInputSchema,
  output: workStorageStateSchema,
});

export type { HostKind } from "./host-kind";
export { BACKUP_STALE_AFTER_MS } from "./schema/backup";
export type { DecisionView } from "./schema/decisions";
export { decisionViewSchema } from "./schema/decisions";
export type { LaneDocumentVersion, LaneView } from "./schema/lanes";
export { laneViewSchema } from "./schema/lanes";
export type { BoardLead, BoardLeadLink, LeadListFacts } from "./schema/leads";
export { RESERVED_LEAD_TAGS, boardLeadSchema } from "./schema/leads";
export type { Milestone } from "./schema/milestones";
export { milestoneSchema } from "./schema/milestones";
export type { PlanningPlanSnapshot, ProjectPlan, ProjectPlanWithMilestones } from "./schema/plans";
export { planEntrySchema, planningPlanSnapshotSchema } from "./schema/plans";
export type {
  ProjectManageInput,
  ProjectManagementPreview,
  ProjectMergeInput,
  ProjectMergeResult,
} from "./schema/project-management";
export type {
  ProjectArchiveAudit,
  ProjectSettings,
  ProjectSettingsRow,
} from "./schema/project-settings";
export type {
  Project,
  ProjectTestTemp,
  ProjectTombstone,
  ProjectUpsertInput,
} from "./schema/projects";
export { projectSchema } from "./schema/projects";
export type { ProfileWeight, UsageLevel } from "./schema/settings/capability";
export {
  profileCapabilityLevels,
  profileWeightLevels,
  usageLevels,
} from "./schema/settings/capability";
export type {
  CapacityAuthorityState,
  CapacityAuthorityValues,
  CapacityInput,
  PlannerModel,
} from "./schema/settings/capacity";
export { MAX_GLOBAL_SLOTS } from "./schema/settings/capacity";
export type { PoolEntry, Profile } from "./schema/settings/pool";
export { poolSchema, profileSchema } from "./schema/settings/pool";
export type { AssignmentRole, UiBoard, UiQueueState } from "./schema/state";
