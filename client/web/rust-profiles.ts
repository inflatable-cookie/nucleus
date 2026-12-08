import { route } from "./rpc-handler";
import type { z } from "zod";
import * as api from "../../shared/board-contracts";
import { isCanonicalProvider } from "../../shared/profile-vocabulary";
import {
  profileCompatibility,
  type NucleusProfile,
  type NucleusProfileInput,
  type NucleusProfileUpdate,
} from "../../shared/profiles";
import { t3codeVocabulary } from "../../hosts/t3code/vocabulary";
import {
  cachedInstances,
  catalogReadAt,
  profileInstanceCatalog,
  vocabularyCatalog,
} from "./rust-profile-catalog";
import {
  efforts,
  profilesSnapshot,
  providers,
  type RustApi,
  type RustNamedProfile,
  type RustProfileUsage,
} from "./rust-api";

type RustProfilesValue = z.infer<typeof profilesSnapshot>["value"];
/** The operator's reason and retry time for a paused group, as Settings stores it. */
export type PauseDetails = NonNullable<RustProfilesValue["pauseDetails"]>;
type Handler = (input: unknown) => Promise<unknown>;

// The pool editor requires a nonempty group field even while a model has no offer.
function poolGroupDefault(profile: RustNamedProfile) {
  const provider = profile.selection.provider;
  return (
    profile.group ??
    profile.providerInstanceId ??
    (isCanonicalProvider(provider) ? t3codeVocabulary.providers[provider]?.key : undefined) ??
    provider
  );
}

/** A Rust profile as the board's stored profile and its dispatch settings. */
export function boardProfile(
  profile: RustNamedProfile,
  effectiveGroups: Readonly<Record<string, string>> = {},
): {
  profile: NucleusProfile;
  pool: api.PoolEntry;
  view: api.Profile;
} {
  const { selection } = profile;
  const effectiveGroup = Object.hasOwn(effectiveGroups, selection.id)
    ? effectiveGroups[selection.id]
    : undefined;
  const stored: NucleusProfile = {
    id: selection.id,
    name: profile.name,
    provider: selection.provider,
    model: selection.model,
    ...(profile.modeId ? { modeId: profile.modeId } : {}),
    ...(selection.effort ? { thinkingOptionId: selection.effort } : {}),
    ...(profile.featureValues ? { featureValues: profile.featureValues } : {}),
    notes: profile.notes ?? "",
  };
  return {
    profile: stored,
    pool: {
      profileId: selection.id,
      enabled: profile.enabled ?? true,
      group: effectiveGroup ?? poolGroupDefault(profile),
      capability: selection.capability,
      weight: selection.weight,
    },
    view: {
      ...stored,
      // Settings rows judge availability from the cached catalogue themselves.
      available: true,
      problem: "",
      supportedThinking: selection.effort ? [selection.effort] : [],
    },
  };
}

function profileCounts(counts: Record<string, number>) {
  return Object.fromEntries(Object.entries(counts).map(([id, count]) => [`profile:${id}`, count]));
}

export function boardProfileUsage(usage: RustProfileUsage) {
  const role = ({ counts, sample }: RustProfileUsage["worker"]) => ({
    counts: profileCounts(counts),
    sample,
  });
  return {
    assignments: { ...usage.groupTotals, ...profileCounts(usage.totals) },
    recentAssignments: {
      ...usage.recent.groups,
      ...profileCounts(usage.recent.counts),
    },
    recentAssignmentSample: usage.recent.sample,
    recentAssignmentRoles: {
      worker: role(usage.worker),
      reviewer: role(usage.reviewer),
    },
  };
}

export function boardSubscriptionAvailability(
  paused: readonly string[],
  limited: Record<string, number>,
  fallbackGroups: readonly string[] = [],
  details: PauseDetails = {},
  now = Date.now(),
): api.UiQueueState["availability"] {
  const groups = new Set([...paused, ...Object.keys(limited)]);
  const rows: api.UiQueueState["availability"] = [];
  for (const group of groups) {
    // Each cause stops blocking at its own time. A passed one is left out, so
    // it can neither read as a pause nor hide another cause for the group.
    const settings = paused.includes(group);
    const detail = settings ? details[group] : undefined;
    const retry = settings ? (detail?.retryAtMs ?? null) : null;
    const until = limited[group];
    if (settings && (retry === null || retry > now)) {
      rows.push({
        group,
        unavailable: true,
        settingsPause: true,
        reason: detail?.reason ?? "Paused in Settings",
        retryAt: retry === null ? null : new Date(retry).toISOString(),
      });
    } else if (until !== undefined && until > now) {
      rows.push({
        group,
        unavailable: true,
        ...(fallbackGroups.includes(group) ? { resetUnknown: true as const } : {}),
        reason: "Provider usage limit",
        retryAt: new Date(until).toISOString(),
      });
    }
  }
  return rows;
}

/** A Settings pause's retry time, in the engine's milliseconds. */
function retryDeadline(retryAt: string | null) {
  if (!retryAt) return null;
  const deadline = Date.parse(retryAt);
  if (!Number.isFinite(deadline))
    throw new Error("Retry time must be an ISO date and time with timezone");
  return deadline;
}

export function createRustProfiles(rust: RustApi) {
  // Identity and pool controls can autosave independently. Order writes from
  // this board so the second edit reads the revision the first edit saved.
  let writes = Promise.resolve();

  function editProfiles(
    edit: (value: RustProfilesValue, effectiveGroups: Record<string, string>) => RustProfilesValue,
  ) {
    const next = writes.then(async () => {
      const current = await rust.domain(profilesSnapshot, "profiles");
      return rust.saveDomain(
        profilesSnapshot,
        "profiles",
        current.revision,
        edit(current.value, current.effectiveGroups),
      );
    });
    writes = next.then(
      () => {},
      () => {},
    );
    return next;
  }

  const handlers: Record<string, Handler> = {
    "profile.vocabulary": route(
      api.readProfileVocabulary.input,
      async (input: { refresh?: boolean }) => {
        const cached = await rust.catalog();
        if (input.refresh && cached.status !== "current") {
          throw new Error(
            cached.status === "pending"
              ? "T3 has not published a catalog yet"
              : "T3's catalog is temporarily unavailable",
          );
        }
        return vocabularyCatalog(cached);
      },
    ),
    "profile.compatibility": route(api.readProfileCompatibility.input, async () => {
      const [cached, current] = await Promise.all([rust.catalog(), rust.storedProfiles()]);
      const instances = cachedInstances(cached);
      const label = t3codeVocabulary.label;
      return {
        hosts: [
          {
            hostId: "t3",
            kind: "t3code" as const,
            label,
            online: cached.status === "current",
            readAt: catalogReadAt(cached),
          },
        ],
        rows: current.value.profiles.map((entry) => {
          const { profile } = boardProfile(entry);
          if (cached.status !== "current")
            return {
              profileId: profile.id,
              hostId: "t3",
              status: "unknown" as const,
              reason: `${label}'s catalog is temporarily unavailable`,
              translated: [],
              launch: null,
            };
          const native = profileInstanceCatalog(instances, profile, entry.providerInstanceId);
          const answer = profileCompatibility(profile, native, t3codeVocabulary);
          return {
            profileId: profile.id,
            hostId: "t3",
            status: answer.status,
            reason: answer.reason,
            translated: answer.translated,
            launch: answer.launch,
          };
        }),
      };
    }),
    "profile.list": route(api.listNucleusProfiles.input, async () => {
      const current = await rust.storedProfiles();
      return {
        profiles: current.value.profiles.map((entry) => boardProfile(entry).profile),
      };
    }),
    // A new profile starts off. Its subscription defaults to the T3 instance
    // until the operator names one.
    "profile.create": route(api.createNucleusProfile.input, async (input: NucleusProfileInput) => {
      const id = input.id ?? crypto.randomUUID();
      const saved = await editProfiles((value) => {
        if (value.profiles.some((entry) => entry.selection.id === id))
          throw new Error(`Profile ${id} already exists`);
        const profile: RustNamedProfile = {
          name: input.name,
          selection: {
            id,
            provider: providers.parse(input.provider),
            model: input.model ?? "",
            effort: efforts.nullish().parse(input.thinkingOptionId) ?? null,
            capability: "worker",
            weight: "default",
          },
          enabled: false,
          ...(input.modeId ? { modeId: input.modeId } : {}),
          ...(input.featureValues && Object.keys(input.featureValues).length
            ? { featureValues: input.featureValues }
            : {}),
          ...(input.notes ? { notes: input.notes } : {}),
        };
        return { ...value, profiles: [...value.profiles, profile] };
      });
      const entry = saved.value.profiles.find((profile) => profile.selection.id === id);
      if (!entry) throw new Error("The engine did not keep that profile.");
      return { profile: boardProfile(entry).profile };
    }),
    // Every field the update leaves out stays as stored, imported options included.
    "profile.update": route(api.updateNucleusProfile.input, async (input: NucleusProfileUpdate) => {
      let found = false;
      const saved = await editProfiles((value) => ({
        ...value,
        profiles: value.profiles.map((entry) => {
          if (entry.selection.id !== input.id) return entry;
          found = true;
          const next: RustNamedProfile = {
            ...entry,
            name: input.name ?? entry.name,
            selection: {
              ...entry.selection,
              provider: providers.optional().parse(input.provider) ?? entry.selection.provider,
              model: input.model ?? entry.selection.model,
              effort:
                input.thinkingOptionId === undefined
                  ? entry.selection.effort
                  : efforts.nullable().parse(input.thinkingOptionId),
            },
          };
          // A pinned T3 instance belongs to its provider.
          if (input.provider && input.provider !== entry.selection.provider)
            delete next.providerInstanceId;
          if (input.modeId !== undefined) {
            if (input.modeId === null) delete next.modeId;
            else next.modeId = input.modeId;
          }
          if (input.featureValues !== undefined) {
            if (input.featureValues === null || !Object.keys(input.featureValues).length)
              delete next.featureValues;
            else next.featureValues = input.featureValues;
          }
          if (input.notes !== undefined) {
            if (input.notes) next.notes = input.notes;
            else delete next.notes;
          }
          return next;
        }),
      }));
      if (!found) throw new Error(`Profile ${input.id} is not stored.`);
      const entry = saved.value.profiles.find((profile) => profile.selection.id === input.id);
      if (!entry) throw new Error("The engine did not keep that profile.");
      return { profile: boardProfile(entry).profile };
    }),
    "profile.remove": route(api.removeNucleusProfile.input, async (input: { id: string }) => {
      let removed = false;
      await editProfiles((value) => ({
        ...value,
        profiles: value.profiles.filter((entry) => {
          const keep = entry.selection.id !== input.id;
          removed ||= !keep;
          return keep;
        }),
      }));
      return { removed };
    }),
    // An unrelated edit leaves the resolved subscription at its default.
    "queue.profile": route(
      api.configureProfile.input,
      async (input: api.PoolEntry & { groupChanged?: boolean }) => {
        const saved = await editProfiles((value, groups) => ({
          ...value,
          profiles: value.profiles.map((entry) => {
            if (entry.selection.id !== input.profileId) return entry;
            const shown = boardProfile(entry, groups).pool;
            const next: RustNamedProfile = {
              ...entry,
              enabled: input.enabled,
              selection: {
                ...entry.selection,
                capability: input.capability ?? entry.selection.capability,
                weight: input.weight,
              },
            };
            if (input.groupChanged !== false && input.group !== shown.group)
              next.group = input.group;
            return next;
          }),
        }));
        const entry = saved.value.profiles.find(
          (profile) => profile.selection.id === input.profileId,
        );
        return {
          ok: true,
          entry: entry ? boardProfile(entry, saved.effectiveGroups).pool : undefined,
        };
      },
    ),
    "queue.availability": route(
      api.availabilityControl.input,
      async (
        input: api.UiQueueState["availability"][number] | { action: "remove"; group: string },
      ) => {
        if (!("action" in input) && input.unavailable === false && input.resetUnknown) {
          if (!input.retryAt) throw new Error("Refresh Profiles to read the current pause.");
          return rust.clearFallbackPause(input.group, Date.parse(input.retryAt));
        }
        const pause = !("action" in input) && input.unavailable !== false;
        await editProfiles((value) => {
          const groups = new Set(value.pausedGroups ?? []);
          const details: PauseDetails = { ...value.pauseDetails };
          if (pause) {
            groups.add(input.group);
            details[input.group] = {
              reason: input.reason.trim() || "Paused in Settings",
              retryAtMs: retryDeadline(input.retryAt),
            };
          } else {
            groups.delete(input.group);
            delete details[input.group];
          }
          const next: RustProfilesValue = {
            ...value,
            pausedGroups: [...groups].sort(),
          };
          // The stored value keeps no empty detail map, as the engine writes it.
          if (Object.keys(details).length) next.pauseDetails = details;
          else delete next.pauseDetails;
          return next;
        });
        return { ok: true };
      },
    ),
  };

  return { handlers };
}
