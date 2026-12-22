import { z } from "zod";

/** The same repository identity as outcomes, lanes and task numbers: normalised origin plus a local path hint. The path hint may be empty when only the origin is known. */
export const projectRepositorySchema = z
  .object({
    origin: z.string().nullable(),
    path: z.string().max(1024).default(""),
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
    // Spec 058 (task 540): the fallback planner thread that answers this project's delegated
    // questions and receives `to: {project}`. It grants nothing else.
    planner: z
      .object({
        agentId: z.string().trim().min(1).max(300),
        setBy: z.string().trim().min(1).max(300),
        setAt: z.string(),
      })
      .strict()
      .nullable()
      .optional(),
    // Spec 070 ruling 70: opt in to requiring the approved head to contain the current base tip before merge.
    requireUpToDateBase: z.boolean().optional(),
    preMergeCheck: z.string().trim().min(1).max(1000).nullable().optional(),
    /** Absent means RAM, the placement every project had before the setting existed. */
    testTemp: projectTestTempSchema.optional(),
    /** Opt-in reused checkout folder names (`<repo>-01`, `-02`, ...) for new ordinary tasks. */
    reuseCheckoutFolders: z.boolean().optional(),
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
    reuseCheckoutFolders: z.boolean().optional(),
  })
  .strict()
  .refine(
    (project) =>
      project.repositories.length === 0
        ? project.primary === undefined
        : project.repositories.length === 1 || Boolean(project.primary),
    "Primary repository is required for a project with several repositories, and a project with none has no primary",
  );

export type ProjectUpsertInput = z.infer<typeof projectUpsertInputSchema>;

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
