import { z } from "zod";
import { projectRepositorySchema, projectSchema } from "./projects";

/**
 * Settings → Projects (nucleus#948): one read for the page. Writes stay on
 * `project.upsert`, `project.set-planner`, `queue.project-dispatch-limit` and
 * `repository.set`. In-flight is always twice the slots (Tom, 2026-11-08).
 */
const projectSettingsProblemSchema = z.union([
  z.enum(["Planner thread is gone", "No planner", "Planner ticket pending"]),
  z.string().startsWith("Planner unroutable: "),
]);

const projectSettingsRepositorySchema = z
  .object({
    repository: projectRepositorySchema,
    primary: z.boolean(),
    base: z.string().optional(),
  })
  .strict();

const projectArchiveAuditSchema = z
  .object({
    actor: z.string().min(1),
    actorLabel: z.string().min(1).optional(),
    reason: z.string(),
    atMs: z.number().int().nonnegative(),
  })
  .strict();

export type ProjectArchiveAudit = z.infer<typeof projectArchiveAuditSchema>;

const projectSettingsRowSchema = z
  .object({
    project: projectSchema,
    repositories: z.array(projectSettingsRepositorySchema),
    slots: z
      .object({
        value: z.number().int().min(0).max(64),
        override: z.number().int().min(0).max(64).nullable(),
      })
      .strict(),
    plannerLive: z.boolean().nullable(),
    /** Whether the project's planner thread holds its participant identity ticket yet. */
    plannerTicket: z.enum(["pending", "issued"]).nullable(),
    problems: z.array(projectSettingsProblemSchema),
    /** Rust engine (Spec 070 ruling 8): an archived project takes no new work. */
    archived: z.boolean().optional(),
    /** Current archive event when the project is archived and the audit committed; null when unavailable. */
    archive: projectArchiveAuditSchema.nullable().optional(),
  })
  .strict();

export type ProjectSettingsRow = z.infer<typeof projectSettingsRowSchema>;

export const projectSettingsSchema = z
  .object({
    defaultSlots: z.number().int().min(0).max(64),
    projects: z.array(projectSettingsRowSchema),
  })
  .strict();

export type ProjectSettings = z.infer<typeof projectSettingsSchema>;
