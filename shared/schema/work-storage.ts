import { z } from "zod";

/**
 * Settings → Storage (nucleus#1526, Spec 070 ruling 19): the Rust engine's
 * active work-volume locations and their stored overrides. A configured path
 * must be canonical, absolute and strictly inside `workRoot`, on the pinned
 * volume, with no symlinked component; the service refuses without falling
 * back to internal storage. A saved change applies the next time the service
 * starts. Retired TypeScript-engine paths (project QA, custodian records,
 * the retired queue locations and their retained roots) are not projected.
 */
const backupSummary = z
  .object({
    verified: z.number().int().nonnegative(),
    newestAt: z.string().nullable(),
    issues: z.number().int().nonnegative(),
  })
  .strict();

const backupInventoryStatusSchema = z
  .object({
    state: z.enum(["fresh", "stale", "incomplete", "unavailable"]),
    error: z.string().min(1).optional(),
  })
  .strict();

export const workStorageStateSchema = z
  .object({
    workRoot: z.string().min(1),
    scratchRoot: z.string().min(1),
    /** The Rust engine only: its log directory (Spec 070 ruling 19). */
    logRoot: z.string().min(1).optional(),
    /** The Rust engine only: install and build output. */
    buildsRoot: z.string().min(1).optional(),
    /** The Rust engine only: its durable home and whether work sits in a Barge pool. */
    home: z.string().min(1).optional(),
    placement: z.enum(["internal", "barge"]).optional(),
    /** The placement in force; a saved change applies on restart. */
    activePlacement: z.enum(["internal", "barge"]).optional(),
    /** The Rust engine only: where its database lives. */
    databaseRoot: z.string().min(1).optional(),
    /**
     * The values `settings.json` itself holds, by field; null means no stored
     * value, so the portable default applies (and an environment override maybe).
     * Environment values are never reported here.
     */
    overrides: z
      .object({
        workRoot: z.string().min(1).nullable(),
        scratchRoot: z.string().min(1).nullable().optional(),
        logRoot: z.string().min(1).nullable().optional(),
        buildsRoot: z.string().min(1).nullable().optional(),
      })
      .strict(),
    /** The Rust engine only: how many configuration backups it keeps and for how long. */
    retention: z
      .object({
        keepNewest: z.number().int().nonnegative(),
        maxAgeDays: z.number().int().nonnegative().nullable(),
      })
      .strict()
      .optional(),
    backups: backupSummary.optional(),
    configBackups: backupSummary.optional(),
    inventoryStatus: backupInventoryStatusSchema.optional(),
    /** A saved change takes effect when the service next starts. */
    appliesOnRestart: z.literal(true),
  })
  .strict();

export type WorkStorageState = z.infer<typeof workStorageStateSchema>;

/** One save: an omitted class keeps its value, and null restores the portable default. */
export const workStorageInputSchema = z
  .object({
    workRoot: z.string().min(1).nullable().optional(),
    scratchRoot: z.string().min(1).nullable().optional(),
    logRoot: z.string().min(1).nullable().optional(),
    buildsRoot: z.string().min(1).nullable().optional(),
    /** The Rust engine only: keep work internal or place it in a Barge pool. */
    placement: z.enum(["internal", "barge"]).optional(),
  })
  .strict();

export type WorkStorageInput = z.infer<typeof workStorageInputSchema>;
