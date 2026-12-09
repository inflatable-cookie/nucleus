import { isRecord } from "./record";
import { profileCapabilityLevels } from "./schema/settings/capability";
import type { ProfileCapability, UsageLevel } from "./schema/settings/capability";
import type { PoolEntry } from "./schema/settings/pool";

type ProfileSettings = PoolEntry;

/** A profile's four capability brackets, lowest first (Tom, 2026-11-19). */
export const PROFILE_CAPABILITY_LEVELS: readonly ProfileCapability[] = profileCapabilityLevels;
/** The bracket names Settings, the board and routing text show. */
export const BRACKET_LABELS: Record<ProfileCapability, string> = {
  mechanical: "Mechanical",
  worker: "Worker",
  heavyweight: "Heavyweight",
  frontier: "Frontier",
};
/**
 * The operator's levels, spelled once for diagnostics and Settings: what a
 * level does, in one line, and the rule behind it.
 */
export const USAGE_LABELS: Record<UsageLevel, { label: string; detail: string; summary: string }> =
  {
    low: {
      label: "Low",
      summary:
        "Starts one bracket below the task; high-complexity work needs permission at submission",
      detail:
        "Every task starts one bracket below the one it may climb to. High and very-high complexity work needs permission when it is submitted. Frontier requires a profile request, as does Heavyweight unless the task starts or climbs there. The reviewer runs one bracket below the worker.",
    },
    normal: {
      label: "Normal",
      summary: "Low complexity on Mechanical, medium and high on Worker, very high on Heavyweight",
      detail:
        "Very-low and low complexity start on Mechanical, medium and high on Worker, and very high on Heavyweight. A high task may climb once to Heavyweight after review changes; a very-high task uses Frontier only on request. The reviewer runs one bracket below the worker.",
    },
    high: {
      label: "High",
      summary: "High-complexity work starts on Heavyweight; Frontier is request-only",
      detail:
        "High and very-high complexity start on Heavyweight; lower complexities start as at Normal. Frontier profiles require an explicit request. The reviewer runs one bracket below a Heavyweight or Frontier worker, and on the worker's bracket otherwise.",
    },
    extra_high: {
      label: "Extra high",
      summary: "Same starting brackets as High, with automatic Frontier selection",
      detail:
        "Every task starts as at High, and no run needs permission. The reviewer runs on the worker's bracket.",
    },
    maximum: {
      label: "Maximum",
      summary: "Low complexity on Worker, medium and high on Heavyweight, very high on Frontier",
      detail:
        "Very-low and low complexity start on Worker, medium and high on Heavyweight, and very high on Frontier. A high task may climb once to Frontier after review changes, and no run needs permission. The reviewer runs on the worker's bracket; the coordinator stays on Mechanical.",
    },
  };

export function saveProfileSettings(pool: PoolEntry[], settings: ProfileSettings): PoolEntry[] {
  const group = settings.group.trim();
  if (!group) throw Error("Subscription group is required");
  return [...pool.filter((p) => p.profileId !== settings.profileId), { ...settings, group }];
}

/**
 * Pool entries a save may store. Identity is the stored Nucleus profile record
 * (nucleus#1492): a new or changed entry must name one of `knownProfileIds`, the
 * stored profiles, and never depends on a host catalog being read. The catalog
 * only decides launch eligibility, so a valid stored profile saves whether or not
 * a host has been read. An entry left unchanged is kept even if its profile has
 * since been removed: one stale entry must not block every other save (live
 * 2026-09-27: a disabled entry for a deleted profile failed every Profile Pool
 * change). Dispatch only draws from the catalog, so a kept stale entry is inert.
 */
const canonical = (value: unknown): string =>
  Array.isArray(value)
    ? `[${value.map(canonical).join(",")}]`
    : isRecord(value)
      ? `{${Object.keys(value)
          .sort()
          .map((k) => `${JSON.stringify(k)}:${canonical(value[k])}`)
          .join(",")}}`
      : (JSON.stringify(value) ?? "null");
export function checkPoolEntries(
  entries: PoolEntry[],
  knownProfileIds: ReadonlySet<string>,
  stored: PoolEntry[],
) {
  if (new Set(entries.map((e) => e.profileId)).size !== entries.length)
    throw Error("Duplicate pool profile");
  const unchanged = new Set(stored.map(canonical));
  for (const entry of entries) {
    if (!knownProfileIds.has(entry.profileId) && !unchanged.has(canonical(entry)))
      throw Error(`Unknown profile ${entry.profileId}: no stored profile has this id`);
    if (entry.group.startsWith("profile:")) throw Error("Subscription group prefix is reserved");
  }
}

function groupIsUnavailable(
  state: { unavailable: boolean; retryAt: string | null },
  at = Date.now(),
) {
  return state.unavailable && (!state.retryAt || Date.parse(state.retryAt) > at);
}

export function activeGroupLimit(
  availability: readonly {
    group: string;
    unavailable: boolean;
    reason: string;
    retryAt: string | null;
  }[],
  group: string,
  at = Date.now(),
) {
  return availability.find((a) => a.group === group && groupIsUnavailable(a, at));
}

/** The soonest recorded retry time still ahead at `at`, or null when none is. */
export function nextRetry(
  availability: readonly { retryAt: string | null }[],
  at = Date.now(),
): number | null {
  let soonest: number | null = null;
  for (const { retryAt } of availability) {
    if (retryAt === null) continue;
    const deadline = Date.parse(retryAt);
    if (deadline > at && (soonest === null || deadline < soonest)) soonest = deadline;
  }
  return soonest;
}

/** One subscription group's availability, as the board reads and writes it. */
export type AvailabilityRow = {
  group: string;
  unavailable: boolean;
  reason: string;
  retryAt: string | null;
  resetUnknown?: true;
  settingsPause?: true;
};

/** When a cause lifts, as a number that sorts an indefinite pause after every deadline. */
const liftAt = (row: AvailabilityRow) =>
  row.retryAt === null ? Number.POSITIVE_INFINITY : Date.parse(row.retryAt);

/**
 * One row per group that is still unavailable, from the operator's Settings
 * pauses and the provider's limits. A cause that has passed is left out, so an
 * expired Settings pause cannot hide a provider limit still blocking the same
 * group, and a group blocked by both returns only after the cause that clears
 * last (an indefinite pause clears last of all). Its row is that cause's row,
 * so the reason, retry time and any fallback-clear control stay truthful.
 */
export function mergeAvailability<T extends AvailabilityRow>(
  settings: readonly T[],
  provider: readonly T[],
  at = Date.now(),
): T[] {
  const groups = new Set([...settings, ...provider].map(({ group }) => group));
  const merged: T[] = [];
  for (const group of groups) {
    const active = [...settings, ...provider].filter(
      (row) => row.group === group && groupIsUnavailable(row, at),
    );
    const first = active[0];
    if (!first) continue;
    merged.push(active.reduce((last, row) => (liftAt(row) > liftAt(last) ? row : last), first));
  }
  return merged;
}
