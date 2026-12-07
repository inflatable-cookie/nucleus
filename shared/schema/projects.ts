import { z } from "zod";
import { laneDrainSchema, projectCloseoutSchema } from "./lanes";
import { projectValidationSchema } from "./validation";
import { projectQaSchema } from "./qa-config";
import { RETIRED_VALIDATION_POLICY_FIELD } from "./repository-identity";
import { PROJECT_OWNER_CANDIDATE_KINDS } from "../owner-candidate-kind";
import { hostKindSchema } from "../host-kind";
import { workspaceProviderSchema } from "./workspace";

/** The same repository identity as outcomes, lanes and task numbers: normalised origin plus a local path hint. The path hint may be empty when only the origin is known. */
export const projectRepositorySchema = z
  .object({
    origin: z.string().nullable(),
    path: z.string().max(1024).default(""),
  })
  .strict();

export const projectReviewerSchema = z
  .object({
    login: z
      .string()
      .trim()
      .min(1)
      .max(200)
      .regex(
        /^[A-Za-z0-9][A-Za-z0-9-]*$/,
        "Reviewer login must be a GitHub login",
      ),
  })
  .strict();

export type ProjectReviewer = z.infer<typeof projectReviewerSchema>;

/**
 * Task 382: one explicit per-repository hosted-check policy. `all` keeps every
 * check blocking — the behaviour every repository had before the setting — and
 * `required` makes only the checks GitHub requires for the PR's base branch
 * blocking, recording every other hosted check as advisory evidence at the
 * exact head. Required GitHub checks, branch rules and protections are never
 * weakened: Queue discovers them from the forge for the exact base and head.
 */
export const repositoryChecksPolicySchema = z.enum(["all", "required"]);
export const repositoryAffectedTestsSchema = z
  .object({ command: z.string().trim().min(1).max(1000) })
  .strict();

export type RepositoryChecksPolicy = z.infer<
  typeof repositoryChecksPolicySchema
>;

export const DEFAULT_REPOSITORY_CHECKS_POLICY: RepositoryChecksPolicy = "all";

export const repositorySettingsSchema = z
  .object({
    repository: projectRepositorySchema,
    scratchNamespace: z
      .string()
      .regex(/^[a-z0-9](?:[a-z0-9-]{0,29}[a-z0-9])?$/)
      .nullable()
      .default(null),
    closeout: projectCloseoutSchema.nullable().default(null),
    validation: projectValidationSchema.nullable().default(null),
    reviewer: projectReviewerSchema.nullable().default(null),
    qa: projectQaSchema.nullable().default(null),
    affectedTests: repositoryAffectedTestsSchema.nullable().default(null),
    // Null is the unconfigured default, so existing rows keep the blocking policy.
    checksPolicy: repositoryChecksPolicySchema.nullable().default(null),
    /** Optional repository host override; null means use the operator and planner defaults. */
    hostKind: hostKindSchema.nullable().default(null),
    /** Optional workspace provider override; null keeps Queue's local git-worktree default. */
    workspaceProvider: workspaceProviderSchema.nullable().default(null),
    note: z.string().max(4000).default(""),
    updatedAt: z.string(),
    revision: z.number().int().nonnegative().default(0),
    /** Rust engine: the base branch tasks start from and merge into. */
    base: z.string().trim().min(1).max(255).optional(),
  })
  .strict();

export type RepositorySettings = z.infer<typeof repositorySettingsSchema>;

/** Origin identity outranks a path hint; a reused path cannot cross known origins. */
export function repositoryMatchSpecificity(
  row: Pick<RepositorySettings, "repository">,
  repoPath: string,
  origin?: string | null,
): 0 | 1 | 2 {
  if (origin && row.repository.origin)
    return row.repository.origin === origin ? 2 : 0;
  if (row.repository.path && row.repository.path === repoPath) return 1;
  return 0;
}

export const repositorySetInputSchema = z
  .object({
    repository: z.string().trim().min(1).max(1024),
    scratchNamespace: z
      .string()
      .regex(/^[a-z0-9](?:[a-z0-9-]{0,29}[a-z0-9])?$/)
      .nullable()
      .optional(),
    // Patch semantics: an absent field is untouched, an explicit null clears it.
    closeout: projectCloseoutSchema.nullable().optional(),
    validation: projectValidationSchema.nullable().optional(),
    reviewer: projectReviewerSchema.nullable().optional(),
    qa: projectQaSchema.nullable().optional(),
    affectedTests: repositoryAffectedTestsSchema.nullable().optional(),
    // Parsed only so the refusal below names the replacement; no stored row keeps it.
    [RETIRED_VALIDATION_POLICY_FIELD]: z.unknown().optional(),
    checksPolicy: repositoryChecksPolicySchema.nullable().optional(),
    workspaceProvider: workspaceProviderSchema.nullable().optional(),
    hostKind: hostKindSchema.nullable().optional(),
    note: z.string().max(4000).optional(),
  })
  .strict()
  .superRefine((input, ctx) => {
    if (input.validationPolicy !== undefined)
      ctx.addIssue({
        code: "custom",
        path: ["validationPolicy"],
        message:
          "validationPolicy is no longer available; put it in the repository's AGENTS.md Validate section",
      });
  });

export type RepositorySetInput = z.input<typeof repositorySetInputSchema>;

export const repositoryQuerySchema = z
  .object({ repository: z.string().trim().min(1).max(1024) })
  .strict();

/** Spec 042: the thread that owns a project's project-level prompts. `assignedBy` is "operator" or the claiming agent's id. */
export const projectOwnerSchema = z
  .object({
    agentId: z.string().trim().min(1).max(300),
    assignedBy: z.string().trim().min(1).max(300),
    assignedAt: z.string(),
    note: z.string().max(4000).default(""),
  })
  .strict();

export type ProjectOwner = z.infer<typeof projectOwnerSchema>;

/** A name the operator and other threads use to address one registered thread. */
export const projectAgentNameSchema = z
  .string()
  .trim()
  .min(1)
  .max(64)
  .regex(
    /^[a-z0-9][a-z0-9-]*$/,
    "Agent name uses lowercase letters, digits and dashes",
  );

/**
 * Task 1110: one named, non-task thread a project registers (a planner, lead or
 * cross-section coordinator). A thread holds at most one name per project, and a
 * name always resolves to one thread: renaming or reassigning it replaces the
 * entry and revokes its participant ticket.
 */
export const projectAgentSchema = z
  .object({
    name: projectAgentNameSchema,
    purpose: z.string().trim().min(1).max(400),
    agentId: z.string().trim().min(1).max(300),
    hostId: z.string().trim().min(1).max(240),
    registeredBy: z.string().trim().min(1).max(300),
    registeredAt: z.string(),
  })
  .strict();

export type ProjectAgent = z.infer<typeof projectAgentSchema>;

/** The project registry accepts a nonempty display name of at most 240 UTF-8 bytes. */
export const projectNameSchema = z
  .string()
  .trim()
  .min(1, "Name is empty")
  .refine((name) => !/\p{Cc}/u.test(name), "Name contains a control character")
  .refine(
    (name) => new TextEncoder().encode(name).length <= 240,
    "Name is over 240 UTF-8 bytes",
  );

/** Where a project's run test temp is allocated (nucleus#1910). RAM is the default; `scratch` keeps it on the scratch drive. */
export const projectTestTempSchema = z.enum(["ram", "scratch"]);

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

/** Spec 042, re-derived for the planner (Spec 058 cutover 5): a project is silent when no planner thread and no live owner record stands behind it. */
export const projectDormant = (
  project: Pick<Project, "owner" | "ownerMissingAt" | "planner">,
): boolean =>
  !project.planner?.agentId &&
  (!project.owner || Boolean(project.ownerMissingAt));

/**
 * A Spec 042 seed id was a thread id prefix until its first liveness check resolved it. The
 * owner role is retired, but an old row can still carry an unresolved seed id.
 */
export const UNRESOLVED_OWNER_SEED = /^[0-9a-f]{8}$/;

/**
 * The drain prompts need a recipient Queue can name: a project with no planner and no live
 * owner record is silent, and an owner id not yet resolved from its seed prefix is not routable.
 */
export const projectOwnerRoutable = (
  project: Pick<Project, "owner" | "ownerMissingAt" | "planner">,
): boolean =>
  !projectDormant(project) &&
  !(
    project.owner &&
    !project.planner?.agentId &&
    UNRESOLVED_OWNER_SEED.test(project.owner.agentId)
  );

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

export const projectRemovalBlockerSchema = z
  .object({
    kind: projectRemovalBlockerKindSchema,
    label: z.string().min(1),
    names: z.array(z.string()),
  })
  .strict();

export type ProjectRemovalBlocker = z.infer<typeof projectRemovalBlockerSchema>;

export type ProjectRemovalBlockerKind = z.infer<
  typeof projectRemovalBlockerKindSchema
>;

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

export const projectOwnerCandidateKindSchema = z.enum(
  PROJECT_OWNER_CANDIDATE_KINDS,
);

export const projectOwnerCandidateSchema = z
  .object({
    id: z.string(),
    title: z.string(),
    workspaceId: z.string().nullable(),
    kind: projectOwnerCandidateKindSchema,
  })
  .strict();
