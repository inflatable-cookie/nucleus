import { z } from "zod";
import { projectRemovalBlockerKindSchema, projectSchema, projectTombstoneSchema } from "./projects";

/** Spec 027: server-authoritative cleanup confirmation, never a filtered board inventory. */
const projectManagementItemSchema = z
  .object({
    kind: projectRemovalBlockerKindSchema,
    id: z.string(),
    label: z.string(),
    shared: z.boolean(),
  })
  .strict();

export const projectRemovalCleanupSchema = z
  .object({
    taskId: z.string(),
    obligationId: z.number().int().positive(),
    label: z.string(),
  })
  .strict();

export const projectManagementPreviewSchema = z
  .object({
    project: projectSchema,
    target: projectSchema.nullable(),
    digest: z.string(),
    items: z.array(projectManagementItemSchema),
    tasks: z.array(z.object({ taskId: z.string(), version: z.number().int().positive() }).strict()),
    checkoutCleanups: z.array(projectRemovalCleanupSchema).optional(),
  })
  .strict();

export type ProjectManagementPreview = z.infer<typeof projectManagementPreviewSchema>;

export const projectManageInputSchema = z
  .object({
    key: projectSchema.shape.key,
    version: z.number().int().positive(),
    digest: z.string().min(1),
    reason: z.string().trim().min(1).max(4000),
    target: projectSchema.shape.key.optional(),
    cancellationOperationId: z.string().optional(),
  })
  .strict();

export type ProjectManageInput = z.infer<typeof projectManageInputSchema>;

/**
 * nucleus#969: move a project into another, in one transaction. Without
 * `repository` every member of `source` becomes a member of `target` and `source`
 * is removed (its name, planner and slot override go; the target's stay, and so
 * does its primary; its saved plan entries join the target's). With `repository`
 * only that member moves; when it is the source's only member the source is
 * removed the same way. Records on the moving repositories follow them. Refused,
 * with nothing changed, while `project.merge-check` names a blocker (nucleus#984).
 */
export const projectMergeInputSchema = z
  .object({
    source: projectSchema.shape.key,
    target: projectSchema.shape.key,
    versions: z
      .object({ source: z.number().int().positive(), target: z.number().int().positive() })
      .strict(),
    repository: z.string().min(1).optional(),
    reason: z.string().trim().min(1).max(4000),
  })
  .strict();

export type ProjectMergeInput = z.infer<typeof projectMergeInputSchema>;

export const projectMergeOutputSchema = z
  .object({
    project: projectSchema,
    source: projectSchema.nullable(),
    tombstone: projectTombstoneSchema.nullable(),
  })
  .strict();

export type ProjectMergeResult = z.infer<typeof projectMergeOutputSchema>;
