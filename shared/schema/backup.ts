import { z } from "zod";

/** Scheduled store snapshots (Spec 028): every 6 hours, plus before every schema migration and on demand (Tom, 2026-10-20). */
const BACKUP_INTERVAL_MS = 6 * 60 * 60 * 1000;

/** The newest snapshot is stale once it is older than one interval plus an hour of grace. */
export const BACKUP_STALE_AFTER_MS = BACKUP_INTERVAL_MS + 60 * 60 * 1000;

/**
 * Spec 028: verified-snapshot health, carried on the board projection so the stale
 * warning needs no `backup.list` poll of its own. `newestSnapshotAt` is the newest
 * verified scheduled snapshot, or null when there is none; `localError` is the last
 * failure recorded for the one backup location, or null.
 */
export const backupHealthSchema = z
  .object({
    newestSnapshotAt: z.string().nullable(),
    localError: z.string().nullable(),
  })
  .strict();
