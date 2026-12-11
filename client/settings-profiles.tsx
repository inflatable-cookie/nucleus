import { useEffect, useState } from "react";
import { useTick } from "./use-tick";
import { ScrollView, Text, View } from "react-native";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useRpc } from "./shell";
import {
  ActionButton,
  Button,
  Field,
  HoverRow,
  Section,
  TabRow,
  muted,
  row,
  type Colors,
} from "./controls";
import { space, type as typeScale, radius } from "./design";
import * as api from "../shared/board-contracts";
import { errorText as failureText } from "./error-text";
import { activeGroupLimit } from "../shared/pool";
import {
  profileCapabilityLevels,
  type PoolEntry,
  type Profile,
  type ProfileUsageState,
  type UiQueueState,
} from "../shared/board-contracts";
import { type NucleusProfile } from "../shared/profiles";
import { ProfileEditor, ProfileRow, quietSaveStatus } from "./settings-profile-editor";
import {
  USAGE_ROLE_TABS,
  catalogAge,
  usageWindow,
  type UsageRole,
} from "./settings-profile-helpers";

/**
 * Display order for the Settings Profiles list: capability-bracket order
 * (`profileCapabilityLevels`: Mechanical, Worker, Heavyweight, Frontier), with
 * profiles that have no or an unknown bracket last, keeping the current
 * relative order within each bracket (nucleus#1398).
 */
function orderProfilesByBracket<T extends { id: string }>(
  profiles: readonly T[],
  pool: readonly Pick<PoolEntry, "profileId" | "capability">[],
): T[] {
  const brackets = new Map(pool.map((entry) => [entry.profileId, entry.capability]));
  const rank = (id: string) => {
    const capability = brackets.get(id);
    if (typeof capability !== "string") return profileCapabilityLevels.length;
    const index = (profileCapabilityLevels as readonly string[]).indexOf(capability);
    return index === -1 ? profileCapabilityLevels.length : index;
  };
  return profiles
    .map((profile, index) => ({ profile, rank: rank(profile.id), index }))
    .sort((a, b) => a.rank - b.rank || a.index - b.index)
    .map((item) => item.profile);
}

export function ProfilesPanel({
  c,
  compact,
  inset,
  state,
  stateError,
  usageReady = true,
  usageError,
  busy,
  savePool,
  saveAvailability,
}: {
  c: Colors;
  compact: boolean;
  inset: number;
  state: (UiQueueState & ProfileUsageState) | null;
  stateError?: unknown;
  usageReady?: boolean;
  usageError?: unknown;
  busy: boolean;
  savePool: (entry: PoolEntry, groupChanged?: boolean) => Promise<void>;
  saveAvailability: (value: UiQueueState["availability"][number]) => Promise<unknown>;
}) {
  const queryClient = useQueryClient();
  const canEdit = state?.canEditSettings === true;
  // A recorded reset time can pass while the engine is otherwise quiet.
  useTick(
    state?.availability.some(({ retryAt }) => retryAt !== null && Date.parse(retryAt) > Date.now())
      ? 30_000
      : null,
  );
  const fetchCompatibility = useRpc(api.readProfileCompatibility);
  // The form's choices: every registered host's catalog in canonical values (task 1158).
  const fetchProfiles = useRpc(api.listNucleusProfiles),
    fetchCatalog = useRpc(api.readProfileVocabulary);
  const createProfile = useRpc(api.createNucleusProfile),
    removeProfile = useRpc(api.removeNucleusProfile);
  const [editor, setEditor] = useState<string | "new" | null>(null);
  // nucleus#1502: which recent-assignment view the usage strips show.
  const [usageRole, setUsageRole] = useState<UsageRole>("all");
  const [created, setCreated] = useState<NucleusProfile | null>(null);
  const [removing, setRemoving] = useState<string | null>(null);
  const [actionStatus, setActionStatus] = useState("");
  const [refreshing, setRefreshing] = useState(false);
  const [refreshError, setRefreshError] = useState("");
  const [refreshStatus, setRefreshStatus] = useState("");
  const profilesQuery = useQuery({
    queryKey: ["nucleus", "profiles"],
    queryFn: () => fetchProfiles({}),
  });
  // Under the profiles key, so every profile write's invalidation refreshes it too.
  const compatibilityQuery = useQuery({
    queryKey: ["nucleus", "profiles", "compatibility"],
    queryFn: () => fetchCompatibility({}),
    staleTime: 15_000,
  });
  const compatibility = compatibilityQuery.data;
  const catalogQuery = useQuery({
    queryKey: ["nucleus", "profile-vocabulary", ""],
    queryFn: () => fetchCatalog({}),
    staleTime: 30_000,
  });
  const catalog = catalogQuery.data;
  const stored = profilesQuery.data?.profiles ?? [];
  const boardProfiles = state?.profiles ?? [];
  const live: {
    id: string;
    name: string;
    stored: NucleusProfile | null;
    board: Profile | null;
  }[] = (() => {
    const map = new Map<
      string,
      {
        id: string;
        name: string;
        stored: NucleusProfile | null;
        board: Profile | null;
      }
    >();
    for (const profile of boardProfiles)
      map.set(profile.id, {
        id: profile.id,
        name: profile.name,
        stored: null,
        board: profile,
      });
    for (const profile of stored) {
      const current = map.get(profile.id);
      if (current) {
        current.stored = profile;
        current.name = profile.name;
      } else
        map.set(profile.id, {
          id: profile.id,
          name: profile.name,
          stored: profile,
          board: null,
        });
    }
    if (created && !map.has(created.id))
      map.set(created.id, {
        id: created.id,
        name: created.name,
        stored: created,
        board: null,
      });
    return orderProfilesByBracket([...map.values()], state?.pool ?? []);
  })();
  useEffect(() => {
    if (created && profilesQuery.data?.profiles.some((profile) => profile.id === created.id))
      setCreated(null);
  }, [created, profilesQuery.data]);
  const panelBusy = busy || Boolean(removing);
  const visibleProfileIds = live.map((profile) => profile.id);
  // The engine caches the catalog T3 last published; this re-reads that cache
  // and never asks T3 for a new one, so the control says reload, not refresh.
  async function refreshCatalog() {
    setRefreshing(true);
    setRefreshError("");
    setRefreshStatus("");
    try {
      const catalog = await fetchCatalog({ refresh: true });
      queryClient.setQueryData(["nucleus", "profile-vocabulary", ""], catalog);
      setRefreshStatus("Reloaded the catalog T3 last published.");
      await queryClient.invalidateQueries({
        queryKey: ["nucleus", "profiles", "compatibility"],
      });
    } catch (error) {
      setRefreshError(failureText(error));
    } finally {
      setRefreshing(false);
    }
  }
  const age = catalogAge(catalogQuery.data?.readAt);
  const status = catalogQuery.data?.cacheStatus;
  useEffect(() => {
    if (status === "current") setRefreshError("");
  }, [status]);
  const catalogNotice =
    status === "pending"
      ? "Waiting for T3 to publish providers and models."
      : status === "stale"
        ? age
          ? "Showing the last catalog from T3."
          : "T3’s provider catalog is temporarily unavailable."
        : refreshStatus;
  const refreshText = refreshing
    ? "Reloading cached providers and models…"
    : age
      ? `Reload cached providers and models · ${age}`
      : "Reload cached providers and models";
  const refreshProfiles = () =>
    queryClient.invalidateQueries({ queryKey: ["nucleus", "profiles"] });
  async function duplicate(profile: NucleusProfile | Profile) {
    setActionStatus("");
    try {
      await createProfile({
        name: `${profile.name} copy`,
        provider: profile.provider,
        model: profile.model,
        ...("modeId" in profile && profile.modeId ? { modeId: profile.modeId } : {}),
        ...("thinkingOptionId" in profile && profile.thinkingOptionId
          ? { thinkingOptionId: profile.thinkingOptionId }
          : {}),
        ...("featureValues" in profile &&
        profile.featureValues &&
        Object.keys(profile.featureValues).length
          ? { featureValues: profile.featureValues }
          : {}),
        ...("notes" in profile && profile.notes ? { notes: profile.notes } : {}),
      });
      await refreshProfiles();
    } catch (error) {
      setActionStatus(`Not saved: ${failureText(error)}`);
    }
  }
  async function remove(id: string) {
    setRemoving(id);
    setActionStatus("");
    try {
      await removeProfile({ id });
      setCreated((current) => (current?.id === id ? null : current));
      if (editor === id) setEditor(null);
      await refreshProfiles();
    } catch (error) {
      setActionStatus(`Not saved: ${failureText(error)}`);
    } finally {
      setRemoving(null);
    }
  }
  const groups = state
    ? [
        ...new Set(
          state.effectiveProfileGroups
            ? Object.values(state.effectiveProfileGroups)
            : state.pool.map((entry) => entry.group),
        ),
      ]
    : [];
  return (
    <ScrollView
      accessibilityLabel="Profiles page"
      style={{
        flex: 1,
        minHeight: 0,
        width: compact ? "auto" : "100%",
        maxWidth: "100%",
      }}
      contentContainerStyle={{
        paddingBottom: inset,
        width: "100%",
        maxWidth: 780,
      }}
    >
      {refreshError && (
        <Text
          accessibilityRole="alert"
          style={{
            color: c.statusWarning,
            fontSize: typeScale.metadata.fontSize,
          }}
        >
          Reload failed: {refreshError}.{age && " Showing the last catalog."}
        </Text>
      )}
      {!refreshError && !refreshing && catalogNotice && (
        <Text
          accessibilityLiveRegion="polite"
          style={{ ...muted(c), fontSize: typeScale.metadata.fontSize }}
        >
          {catalogNotice}
        </Text>
      )}
      {catalogQuery.error && (
        <Text
          accessibilityRole="alert"
          style={{
            color: c.statusWarning,
            fontSize: typeScale.metadata.fontSize,
          }}
        >
          The providers and models could not be read: {failureText(catalogQuery.error)}
        </Text>
      )}
      <Section
        c={c}
        title="Profiles"
        label="Stored profiles"
        status={quietSaveStatus(actionStatus) || null}
        description="A profile is a provider and model a registered host can run, and how Nucleus uses it for dispatch. Each host translates it to its own names. Weight and capability sit in the editor. Usage strips compare recent assignments across this list, from cool to warm, for all roles or for one role at a time; a full strip means that profile is busiest in the list for the chosen view. Each view covers up to its last 50 recorded assignments."
        action={
          <View style={{ ...row, flexWrap: "nowrap" }}>
            <ActionButton
              c={c}
              action="refresh"
              tip={refreshText}
              label="Reload cached providers and models"
              busy={refreshing}
              onPress={() => void refreshCatalog()}
            />
            <ActionButton
              c={c}
              action="add"
              label="Add profile"
              disabled={!canEdit || panelBusy || editor === "new"}
              onPress={() => setEditor("new")}
            />
          </View>
        }
      >
        {state && usageReady && (
          <View style={{ gap: space.xs }}>
            <TabRow
              c={c}
              label="Usage view"
              tabs={USAGE_ROLE_TABS}
              value={usageRole}
              onChange={setUsageRole}
              nowrap
            />
            {usageWindow(state, usageRole).sample === 0 && (
              <Text style={{ ...muted(c), fontSize: typeScale.metadata.fontSize }}>
                {usageRole === "all"
                  ? "No recorded assignments yet. Strips fill as profiles take work."
                  : `No recorded ${USAGE_ROLE_TABS.find((tab) => tab.id === usageRole)?.noun} assignments yet. Strips fill as this role is assigned work.`}
              </Text>
            )}
          </View>
        )}
        {canEdit && editor === "new" && (
          <ProfileEditor
            key="new"
            c={c}
            catalog={catalog}
            initial={null}
            entry={null}
            state={state}
            busy={panelBusy}
            poolSaveStatus=""
            onCreated={(profile) => {
              setCreated(profile);
              setEditor(profile.id);
            }}
            onClose={() => setEditor(null)}
          />
        )}
        {live.map((item) => {
          const profile = item.stored ?? item.board;
          if (!profile) return null;
          return (
            <ProfileRow
              key={item.id}
              visibleProfileIds={visibleProfileIds}
              usageRole={usageRole}
              usageReady={usageReady}
              c={c}
              profile={profile}
              board={item.board}
              stored={item.stored}
              compatibility={compatibility}
              catalog={catalog}
              state={state}
              busy={panelBusy}
              canEdit={canEdit}
              editing={editor === item.id}
              poolSave={savePool}
              onEdit={() => setEditor(editor === item.id ? null : item.id)}
              onCreated={(profile) => {
                setCreated(profile);
                setEditor(profile.id);
              }}
              onDuplicate={() => void duplicate(profile)}
              onRemove={() => remove(item.id)}
              actionStatus={actionStatus}
            />
          );
        })}
        {profilesQuery.error && (
          <View style={{ ...row, flexWrap: "wrap" }}>
            <Text accessibilityRole="alert" style={{ color: c.statusWarning, flexShrink: 1 }}>
              Could not read profiles: {failureText(profilesQuery.error)}
            </Text>
            <Button
              small
              c={c}
              text={profilesQuery.isFetching ? "Retrying…" : "Retry"}
              disabled={profilesQuery.isFetching}
              onPress={() => void profilesQuery.refetch()}
            />
          </View>
        )}
        {profilesQuery.isPending && !live.length && <Text style={muted(c)}>Reading profiles…</Text>}
        {!live.length && profilesQuery.isSuccess && editor !== "new" && (
          <Text style={muted(c)}>No profiles yet. Add one from what your hosts can run.</Text>
        )}
      </Section>
      <View>
        <Section
          c={c}
          title="Subscriptions"
          label="Subscriptions"
          last
          endsInRow={Boolean(state && groups.length)}
          description="Profiles that share a provider subscription form one group. An unavailable group leaves selection until its retry time or a reset."
        >
          {(!state || !usageReady) && (
            <Text style={muted(c)}>
              {stateError || usageError
                ? "Could not read subscriptions."
                : "Reading subscriptions…"}
            </Text>
          )}
          {state && usageReady && !groups.length && (
            <Text style={muted(c)}>None yet. Add a profile first.</Text>
          )}
          {state &&
            usageReady &&
            groups.map((group) => (
              <Availability
                key={`${group}-${JSON.stringify(state.availability.find((a) => a.group === group))}`}
                c={c}
                group={group}
                state={state}
                busy={busy}
                canEdit={canEdit}
                save={saveAvailability}
              />
            ))}
        </Section>
      </View>
    </ScrollView>
  );
}

/**
 * One subscription group. Its row names the state only; the counts, the reason and the
 * pause sit in the opened editor, with the pause at its bottom.
 */
function Availability({
  c,
  group,
  state,
  busy,
  canEdit,
  save,
}: {
  c: Colors;
  group: string;
  state: UiQueueState & ProfileUsageState;
  busy: boolean;
  canEdit: boolean;
  save: (v: UiQueueState["availability"][number]) => Promise<unknown>;
}) {
  const current = state.availability.find((a) => a.group === group);
  const [editing, setEditing] = useState(false),
    [reason, setReason] = useState(current?.reason ?? ""),
    [retryAt, setRetryAt] = useState(current?.retryAt ?? "");
  const paused = Boolean(activeGroupLimit(state.availability, group));
  // The operator's own pause can be lifted before its retry time; a provider
  // limit clears only through its fallback control and keeps its deadline.
  const resumable = paused && current?.settingsPause === true;
  const clearable = paused && current?.resetUnknown === true;
  const control = clearable
    ? `Clear ${group} pause`
    : resumable && current.retryAt
      ? `Resume ${group}`
      : `Reset ${group}`;
  return (
    <View
      style={{
        gap: space.xs,
        paddingVertical: space.xs,
      }}
    >
      <HoverRow c={c}>
        <View style={row}>
          <Text style={{ color: c.foreground, fontWeight: "600", flex: 1 }}>{group}</Text>
          <Text
            style={{
              color: paused ? c.statusWarning : c.foregroundMuted,
              fontSize: typeScale.metadata.fontSize,
            }}
          >
            {paused && current?.resetUnknown && current.retryAt
              ? `Reset unknown, clear in Profiles after topping up. Automatic retry at ${new Date(current.retryAt).toLocaleString()}.`
              : paused
                ? current?.retryAt
                  ? `Unavailable until ${new Date(current.retryAt).toLocaleString()}`
                  : "Unavailable"
                : "Available"}
          </Text>
          {canEdit && paused && (clearable || resumable || !current?.retryAt) && (
            <Button
              small
              c={c}
              text={control}
              disabled={busy}
              onPress={() =>
                void save({
                  group,
                  unavailable: false,
                  reason: clearable ? "Reset by operator" : "Resumed by operator",
                  retryAt: clearable ? current?.retryAt : null,
                  ...(clearable && { resetUnknown: true }),
                })
              }
            />
          )}
          {canEdit && (
            <ActionButton
              c={c}
              action={editing ? "close" : paused ? "edit" : "pause"}
              label={`${editing ? "Close" : paused ? "Edit" : "Pause"} ${group}`}
              onPress={() => setEditing(!editing)}
            />
          )}
        </View>
      </HoverRow>
      {canEdit && editing && (
        <View
          style={{
            gap: space.xs,
            padding: space.sm,
            backgroundColor: c.surface1,
            borderRadius: radius.control,
          }}
        >
          <Text
            style={{ ...muted(c), fontSize: typeScale.metadata.fontSize }}
          >{`${state.recentAssignments[group] ?? 0} recent · ${state.assignments[group] ?? 0} total`}</Text>
          {paused && current?.reason && (
            <Text style={{ color: c.statusWarning }}>Reason: {current.reason}</Text>
          )}
          <Field
            c={c}
            label="Reason"
            value={reason}
            onChange={setReason}
            placeholder="Usage limit reached"
          />
          <Field
            c={c}
            label="Retry at"
            value={retryAt}
            onChange={setRetryAt}
            placeholder="2026-09-12T09:00:00Z"
          />
          <Button
            small
            c={c}
            text={`Mark ${group} unavailable`}
            disabled={busy}
            onPress={() =>
              void save({
                group,
                unavailable: true,
                reason: reason || "Paused by operator",
                retryAt: retryAt || null,
              })
            }
          />
        </View>
      )}
    </View>
  );
}
