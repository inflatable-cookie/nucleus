import { z } from "zod";
import { laneDrainSchema } from "./lanes";

/** The same repository identity as outcomes, lanes and task numbers: normalised origin plus a local path hint. The path hint may be empty when only the origin is known. */
export const projectRepositorySchema = z
  .object({
    origin: z.string().nullable(),
    path: z.string().max(1024).default(""),
  })
  .strict();

/** Spec 042: the thread that owns a project's project-level prompts. `assignedBy` is "operator" or the claiming agent's id. */
const projectOwnerSchema = z
  .object({
    agentId: z.string().trim().min(1).max(300),
    assignedBy: z.string().trim().min(1).max(300),
    assignedAt: z.string(),
    note: z.string().max(4000).default(""),
  })
  .strict();

/** A name the operator and other threads use to address one registered thread. */
export const projectAgentNameSchema = z
  .string()
  .trim()
  .min(1)
  .max(64)
  .regex(/^[a-z0-9][a-z0-9-]*$/, "Agent name uses lowercase letters, digits and dashes");

/**
 * Task 1110: one named, non-task thread a project registers (a planner, lead or
 * cross-section coordinator). A thread holds at most one name per project, and a
 * name always resolves to one thread: renaming or reassigning it replaces the
 * entry and revokes its participant ticket.
 */
const projectAgentSchema = z
  .object({
    name: projectAgentNameSchema,
    purpose: z.string().trim().min(1).max(400),
    agentId: z.string().trim().min(1).max(300),
    hostId: z.string().trim().min(1).max(240),
    registeredBy: z.string().trim().min(1).max(300),
    registeredAt: z.string(),
  })
  .strict();

/** The project registry accepts a nonempty display name of at most 240 UTF-8 bytes. */
export const projectNameSchema = z
  .string()
  .trim()
  .min(1, "Name is empty")
  .refine((name) => !/\p{Cc}/u.test(name), "Name contains a control character")
  .refine((name) => new TextEncoder().encode(name).length <= 240, "Name is over 240 UTF-8 bytes");

/** Where a project's run test temp is allocated (nucleus#1910). RAM is the default; `scratch` keeps it on the scratch drive. */
const projectTestTempSchema = z.enum(["ram", "scratch"]);

export type ProjectTestTemp = z.infer<typeof projectTestTempSchema>;

export const projectSchema = z
  .object({
    key: z.string().regex(/^[a-z][a-z0-9]*(?:-[a-z0-9]+)*$/),
    name: projectNameSchema,
    // Rust board snapshot only, for migrating a selection saved before identity-based keys.
    version: z.number().int().positive().default(1),
    repositories: z.array(
      projectRepositorySchema.refine(
        (repo) => Boolean(repo.origin || repo.path),
        "Repository needs an origin or path",
      ),
    ),
    primary: projectRepositorySchema.nullable(),
    // Spec 041: the open next-aim episode while the project's board is drained; operational, re-forms from activity.
    drain: laneDrainSchema.nullable().default(null),
    // Spec 042, retired 2026-11-02 (Spec 058 cutover 5): the owner role is gone. The field stays on
    // old rows — and on projects the one-time migration converted — as readable history; nothing routes by it.
    owner: projectOwnerSchema.nullable().optional(),
    ownerMissingAt: z.string().nullable().optional(),
    ownerCheckedAt: z.string().nullable().optional(),
    // Spec 058 (task 540): the fallback planner thread that answers this project's delegated
    // questions and receives `to: {project}`; `name` is its address in `agents`. It grants nothing else.
    planner: z
      .object({
        agentId: z.string().trim().min(1).max(300),
        name: projectAgentNameSchema.optional(),
        setBy: z.string().trim().min(1).max(300),
        setAt: z.string(),
      })
      .strict()
      .nullable()
      .optional(),
    // Task 1110: every named, non-task thread the project registers. Absent on rows written before it.
    agents: z.array(projectAgentSchema).max(100).optional(),
    // Spec 070 ruling 70: opt in to requiring the approved head to contain the current base tip before merge.
    requireUpToDateBase: z.boolean().optional(),
    preMergeCheck: z.string().trim().min(1).max(1000).nullable().optional(),
    /** Absent means RAM, the placement every project had before the setting existed. */
    testTemp: projectTestTempSchema.optional(),
  })
  .strict()
  .refine(
    ({ repositories, primary }) =>
      primary === null
        ? repositories.length === 0
        : repositories.some((repo) =>
            repo.origin && primary.origin
              ? repo.origin === primary.origin
              : Boolean(repo.path && repo.path === primary.path),
          ),
    "Primary repository must belong to the project",
  );

export type Project = z.infer<typeof projectSchema>;

/**
 * Spec 027: removing a project record writes a permanent tombstone so an export
 * or import never resurrects it, mirroring the submission tombstones (Spec 029).
 */
export const projectTombstoneSchema = z
  .object({
    key: projectSchema.shape.key,
    repositories: projectSchema.shape.repositories,
    reason: z.string().trim().min(1).max(4000),
    removedAt: z.string(),
  })
  .strict();

export type ProjectTombstone = z.infer<typeof projectTombstoneSchema>;

/**
 * Spec 027: one reason a project cannot be removed. The board's confirmation and
 * the removal refusal read the same list from Queue, never a recomputed view.
 */
export const projectRemovalBlockerKindSchema = z.enum([
  "task",
  "lead",
  "papercut",
  "decision",
  "lane",
  "submission",
  "operation",
  "qa",
]);

export const projectUpsertInputSchema = z
  .object({
    key: projectSchema.shape.key,
    name: projectSchema.shape.name,
    repositories: projectSchema.shape.repositories,
    primary: projectRepositorySchema.optional(),
    /**
     * Create only (Settings → Add project, nucleus#949): refused when a project with this
     * key exists, checked in the store's write transaction, so a client choosing a key from
     * a stale list can never update another project. Omitted, the call is an upsert.
     */
    create: z.literal(true).optional(),
    requireUpToDateBase: z.boolean().optional(),
    preMergeCheck: z.string().trim().min(1).max(1000).nullable().optional(),
    testTemp: projectTestTempSchema.optional(),
  })
  .strict()
  .refine(
    (project) => project.repositories.length === 1 || Boolean(project.primary),
    "Primary repository is required for a project with several repositories",
  );

export type ProjectUpsertInput = z.infer<typeof projectUpsertInputSchema>;

export const projectQuerySchema = z.union([
  z.object({ key: z.string().min(1) }).strict(),
  // Last so the typed input resolves a project by repository; the legacy string
  // form below is still accepted at runtime and refused with a migration pointer
  // by the handler.
  z.object({ repository: projectRepositorySchema }).strict(),
  z.object({ repository: z.string().min(1) }).strict(),
]);

/** Spec 058 (task 540): the operator or the planner thread itself names the project's fallback planner; null clears it. */
export const projectSetPlannerInputSchema = z
  .object({
    key: projectSchema.shape.key,
    agentId: z.string().trim().min(1).max(300).nullable(),
    /** The calling thread; the CLI resolves its Nucleus ticket or host identity, and the board fills the operator. */
    setBy: z.string().trim().min(1).max(300).default("operator"),
    /** Optional reason, recorded beside the change in the project's event history. */
    note: z.string().trim().max(2000).optional(),
  })
  .strict();
