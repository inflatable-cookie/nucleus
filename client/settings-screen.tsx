import { RUST_PROFILE_USAGE_KEY, rustProfileUsage } from "./rust-contracts";
import { errorText } from "./error-text";
import { ProfilesPanel } from "./settings-profiles";
import React, { useEffect, useState } from "react";
import { ScrollView, Text, View } from "react-native";
import { replaceEqualDeep, skipToken, useQuery, useQueryClient } from "@tanstack/react-query";
import { useRpc, type BoardSurfaceProps } from "./shell";
import { ActionButton, Button, LabelHelp, TabRow, row } from "./controls";
import { space } from "./design";
import { PopoverHost } from "./popover";
import { BOARD_STATE_KEY, useBoardState } from "./board-state";
import * as api from "../shared/board-contracts";
import { BACKUP_STALE_AFTER_MS } from "../shared/board-contracts";
import { settingsViews } from "../shared/queue-navigation";
import { mergeAvailability, nextRetry } from "../shared/pool";
import { useTick } from "./use-tick";
import { useSettingsSection } from "./settings-hint";
import { StoragePanel } from "./storage-settings";
import { DispatchLimits, type PendingOverrideRemovalPhase } from "./limits";
import { HostsPanel } from "./hosts-settings";
import { ProjectsSection } from "./projects-settings";
import { GitHubReviewerSettings } from "./web/github-reviewer-settings";
import { McpTokensSettings } from "./web/mcp-tokens";
import { DevicesSettings } from "./web/device-pairing";
/** A board from a service that predates Spec 052 carries no dispatch routing policy. */

/**
 * Queue's native Settings screen (Spec 026 / nucleus#934, Spec 070 rulings 16 and 17):
 * Dispatch limits, Profiles (with Subscriptions beneath them, nucleus#963), Projects,
 * Hosts (nucleus#1325), Storage (including backup summaries), GitHub and Devices live here,
 * one row of tabs at every width.
 * The header's Settings icon opens this screen through `openSettings`; the board
 * chooser's settings icon opens it at Projects through the section hint.
 */
export function QueueSettingsScreen({ theme }: BoardSurfaceProps) {
  const c = theme.colors;
  const [width, setWidth] = useState(0);
  // The layout follows the measured width of the Settings screen itself, never the
  // host's compact flag (task 923). The tabs are the same at every width
  // (nucleus#963); compact only tightens the inset and the panels inside.
  const compact = width > 0 && width < 700;
  const inset = compact ? 16 : 24;
  const { stateQuery, state } = useBoardState();
  const canManageGitHub = state?.canEditSettings === true;
  const canManageSettings = state?.canEditSettings !== false;
  const fetchProjectSettings = useRpc(api.projectSettings),
    upsertProject = useRpc(api.projectUpsert);
  const setProjectPlanner = useRpc(api.projectSetPlanner);
  const setProfile = useRpc(api.configureProfile),
    setAvailability = useRpc(api.availabilityControl),
    setUsage = useRpc(api.configureUsage),
    setCapacity = useRpc(api.configureCapacity),
    setProjectLimit = useRpc(api.configureProjectDispatchLimit);
  const fetchWorkStorage = useRpc(api.workStorage),
    saveWorkStorage = useRpc(api.saveWorkStorage);
  const mergeProject = useRpc(api.projectMerge);
  const queryClient = useQueryClient();
  const [settingsTab, setSettingsTab] = useSettingsSection("capacity");
  useEffect(() => {
    if (state?.canEditSettings === false && settingsTab !== "profiles" && settingsTab !== "hosts")
      setSettingsTab("profiles");
  }, [state, settingsTab, setSettingsTab]);
  const fetchProfileUsage = useRpc(rustProfileUsage);
  const profileUsageQuery = useQuery({
    queryKey: RUST_PROFILE_USAGE_KEY,
    queryFn: () => fetchProfileUsage({}),
    enabled: settingsTab === "profiles",
  });
  const profileUsage = profileUsageQuery.data;
  const profileState =
    state && profileUsage
      ? {
          ...state,
          ...profileUsage,
          // Both causes gate dispatch, so one row names the cause that clears
          // last rather than the board's row hiding the provider's.
          availability: mergeAvailability(state.availability, profileUsage.availability),
        }
      : state
        ? {
            ...state,
            assignments: {},
            recentAssignments: {},
            recentAssignmentSample: 0,
            recentAssignmentRoles: {
              worker: { counts: {}, sample: 0 },
              reviewer: { counts: {}, sample: 0 },
            },
          }
        : state;
  // A recorded retry time can pass while the screen is open. Wake then, so a
  // merged pause row follows its cause instead of keeping a finished one.
  const retryPending = nextRetry([
    ...(state?.availability ?? []),
    ...(profileUsage?.availability ?? []),
  ]);
  useTick(retryPending === null ? null : 30_000);
  // The list is saved data only: it never waits on a host.
  const projectsQuery = useQuery({
    queryKey: ["nucleus", "project-settings"],
    queryFn: () => fetchProjectSettings({}),
    enabled: settingsTab === "projects",
  });
  // The project open in the editor, and only it, gets its live planner state.
  // Its key is cleared when the tab changes away.
  const [focusKey, setFocusKey] = useState<string | null>(null);
  useEffect(() => {
    if (settingsTab !== "projects") setFocusKey(null);
  }, [settingsTab]);
  const focusQuery = useQuery({
    queryKey: ["nucleus", "project-settings", "focus", focusKey],
    queryFn: focusKey === null ? skipToken : () => fetchProjectSettings({ project: focusKey }),
    enabled: settingsTab === "projects" && focusKey !== null,
  });
  // Settings uses this read for Storage and the backup health notice above its tabs.
  const storageQuery = useQuery({
    queryKey: ["nucleus", "work-storage"],
    queryFn: () => fetchWorkStorage({}),
    enabled: true,
  });
  // Settings-only capacity writes need the values in force and the record of
  // applied changes. It is a separate read because the board projection keeps its
  // shape (service-boundary contract).
  const fetchCapacityState = useRpc(api.capacityState);
  const capacityStateQuery = useQuery({
    queryKey: ["nucleus", "capacity-state"],
    queryFn: () => fetchCapacityState({}),
    enabled: settingsTab === "capacity",
  });
  const fetchCatalog = useRpc(api.readProfileVocabulary);
  const catalogQuery = useQuery({
    queryKey: ["nucleus", "profile-vocabulary", ""],
    queryFn: () => fetchCatalog({}),
    enabled: settingsTab === "capacity" && Boolean(capacityStateQuery.data?.plannerModel),
    staleTime: 30_000,
  });
  // Settings → Hosts: the one host status card, read while the tab is open.
  const fetchHosts = useRpc(api.hostList);
  const hostsQuery = useQuery({
    queryKey: ["nucleus", "hosts"],
    queryFn: () => fetchHosts({}),
    enabled: settingsTab === "hosts",
  });
  const rustBackups = storageQuery.data?.backups;
  const newestBackupAt = rustBackups?.newestAt ?? null;
  const backupAgeMs = newestBackupAt ? Date.now() - Date.parse(newestBackupAt) : Infinity;
  const backupStale = Boolean(storageQuery.data) && backupAgeMs > BACKUP_STALE_AFTER_MS;
  const backupError = (rustBackups?.issues ?? 0) > 0 ? "Some backups could not be verified." : null;
  const [error, setError] = useState(""),
    [busy, setBusy] = useState(false);
  const [profileSaveError, setProfileSaveError] = useState<{
    profileId: string;
    message: string;
  } | null>(null);
  const dismissibleError = error || profileSaveError?.message;
  const [pendingOverrideRemovals, setPendingOverrideRemovals] = useState<
    Record<string, PendingOverrideRemovalPhase>
  >({});
  const setRemovalPhase = (projectKey: string, phase: PendingOverrideRemovalPhase | null) =>
    setPendingOverrideRemovals((prev) => {
      if (phase === null) {
        if (!Object.hasOwn(prev, projectKey)) return prev;
        const { [projectKey]: _, ...rest } = prev;
        return rest;
      }
      return { ...prev, [projectKey]: phase };
    });
  // Dispatch limits save as they change (Tom, 2026-10-22: "auto save rather than
  // needing manual save buttons"): the write, then a fresh board. A failure throws
  // to the section's autosave, which shows it beside the control.
  async function persist(fn: () => Promise<unknown>): Promise<void> {
    await fn();
    await queryClient.refetchQueries({
      queryKey: ["nucleus", "state"],
      exact: true,
    });
  }
  async function saveProjectLimit(value: {
    projectKey: string;
    limit: number | null;
  }): Promise<void> {
    if (value.limit !== null) {
      await persist(() => setProjectLimit(value));
      await queryClient.invalidateQueries({
        queryKey: ["nucleus", "project-settings"],
      });
      return;
    }
    setRemovalPhase(value.projectKey, "saving");
    try {
      await setProjectLimit(value);
    } catch (error_) {
      setRemovalPhase(value.projectKey, null);
      throw error_;
    }
    setRemovalPhase(value.projectKey, "refreshing");
    try {
      await queryClient.refetchQueries(
        { queryKey: ["nucleus", "state"], exact: true },
        { throwOnError: true },
      );
      await queryClient.invalidateQueries({
        queryKey: ["nucleus", "project-settings"],
      });
    } catch (error_) {
      setError(`Override removed, but refresh failed: ${errorText(error_)}`);
    } finally {
      setRemovalPhase(value.projectKey, null);
    }
  }
  async function act(fn: () => Promise<unknown>): Promise<boolean> {
    setBusy(true);
    setError("");
    try {
      await fn();
      await queryClient.refetchQueries({
        queryKey: ["nucleus", "state"],
        exact: true,
      });
      return true;
    } catch (error_) {
      setError(errorText(error_));
      return false;
    } finally {
      setBusy(false);
    }
  }
  // Every popover on the screen renders in this host's layer, above the sections (Tom, 2026-11-08).
  return (
    <PopoverHost style={{ width: "100%" }}>
      <View
        accessibilityLabel="Nucleus settings"
        onLayout={(event) => setWidth(event.nativeEvent.layout.width)}
        style={{
          flex: 1,
          width: "100%",
          minWidth: 0,
          minHeight: 0,
          backgroundColor: c.surface0,
          paddingTop: inset,
          gap: space.md,
        }}
      >
        {(dismissibleError || stateQuery.error || state?.error) && (
          <View style={{ ...row, flexWrap: "nowrap" }}>
            <Text accessibilityRole="alert" style={{ color: c.statusDanger, flex: 1 }}>
              {dismissibleError || String(stateQuery.error || state?.error)}
            </Text>
            {dismissibleError && (
              <ActionButton
                c={c}
                action="close"
                label="Dismiss error"
                onPress={() => {
                  if (error) setError("");
                  else setProfileSaveError(null);
                }}
              />
            )}
          </View>
        )}
        {/* Short tabs fit one line at the 640–700 point settings column (nucleus#963). */}
        <TabRow
          c={c}
          label="Settings sections"
          nowrap
          tabs={settingsViews
            .map((view) => ({
              id: view.id,
              text: view.short,
              label: view.label,
            }))
            .filter(
              (tab) =>
                (canManageSettings &&
                  (canManageGitHub || (tab.id !== "github-accounts" && tab.id !== "mcp-tokens"))) ||
                tab.id === "profiles" ||
                tab.id === "hosts" ||
                (!state && tab.id !== "github-accounts" && tab.id !== "mcp-tokens"),
            )}
          value={settingsTab}
          onChange={setSettingsTab}
        />
        <View style={{ flex: 1, minWidth: 0, minHeight: 0, gap: space.sm }}>
          {(backupStale || backupError) && (
            <View style={row}>
              {backupError ? (
                <LabelHelp
                  c={c}
                  label="Backups are failing"
                  text={backupError}
                  color={c.statusWarning}
                />
              ) : (
                <Text accessibilityRole="alert" style={{ color: c.statusWarning, flexShrink: 1 }}>
                  {newestBackupAt
                    ? `Newest verified backup ${Math.floor(backupAgeMs / 60000)} min ago`
                    : "No verified backup yet"}
                </Text>
              )}
              {canManageSettings && (
                <Button c={c} small text="Open Storage" onPress={() => setSettingsTab("storage")} />
              )}
            </View>
          )}
          {settingsTab === "profiles" && (
            <ProfilesPanel
              c={c}
              compact={compact}
              inset={inset}
              state={profileState ?? null}
              stateError={stateQuery.error}
              usageReady={Boolean(profileUsage)}
              usageError={profileUsageQuery.error}
              busy={busy}
              savePool={async (entry, groupChanged) => {
                try {
                  const expected = api.poolSchema.parse({
                    ...entry,
                    group: entry.group.trim(),
                  });
                  const saved = await setProfile({ ...expected, groupChanged });
                  const confirmed =
                    groupChanged === false && saved.entry
                      ? { ...saved.entry, group: expected.group }
                      : saved.entry;
                  if (replaceEqualDeep(expected, confirmed) !== expected)
                    throw new Error(
                      "The service could not confirm the profile settings it stored.",
                    );
                  setProfileSaveError((current) =>
                    current?.profileId === entry.profileId ? null : current,
                  );
                  void queryClient.invalidateQueries({
                    queryKey: BOARD_STATE_KEY,
                  });
                } catch (error) {
                  setProfileSaveError({
                    profileId: entry.profileId,
                    message: `Profile settings could not be saved. ${errorText(error)}`,
                  });
                  throw error;
                }
              }}
              saveAvailability={(value) => act(() => setAvailability(value))}
            />
          )}
          {settingsTab === "capacity" && state && canManageSettings && (
            <ScrollView
              style={{ flex: 1, minHeight: 0 }}
              contentContainerStyle={{
                paddingBottom: inset,
                width: "100%",
                maxWidth: 780,
              }}
            >
              <DispatchLimits
                c={c}
                state={state}
                busy={busy}
                authority={capacityStateQuery.data}
                authorityError={capacityStateQuery.error}
                retryAuthority={() => void capacityStateQuery.refetch()}
                catalog={catalogQuery.data}
                refreshBoard={() => stateQuery.refetch()}
                saveUsage={(level, until) => persist(() => setUsage({ level, until }))}
                saveCapacity={(value) =>
                  persist(async () => {
                    await setCapacity(value);
                    await queryClient.refetchQueries({
                      queryKey: ["nucleus", "capacity-state"],
                      exact: true,
                    });
                  })
                }
                saveProjectLimit={saveProjectLimit}
                pendingOverrideRemovals={pendingOverrideRemovals}
              />
            </ScrollView>
          )}
          {settingsTab === "hosts" && (
            <ScrollView
              style={{ flex: 1, minHeight: 0 }}
              contentContainerStyle={{
                paddingBottom: inset,
                width: "100%",
                maxWidth: 780,
              }}
            >
              <HostsPanel
                c={c}
                list={hostsQuery.data}
                loading={hostsQuery.isPending}
                loadError={hostsQuery.error}
                retry={() => void hostsQuery.refetch()}
              />
            </ScrollView>
          )}
          {settingsTab === "projects" && canManageSettings && (
            <ProjectsSection
              c={c}
              compact={compact}
              inset={inset}
              query={projectsQuery}
              onFocus={setFocusKey}
              edit={{
                saveProject: (input) => upsertProject(input),
                setPlanner: (input) => setProjectPlanner({ ...input, setBy: "operator" }),
                merge: (input) => mergeProject(input),
                refresh: () =>
                  Promise.all([
                    queryClient.refetchQueries({
                      queryKey: ["nucleus", "project-settings"],
                    }),
                    queryClient.refetchQueries({
                      queryKey: ["nucleus", "state"],
                      exact: true,
                    }),
                  ]),
                focus: {
                  row: focusQuery.data?.projects[0],
                  error: focusQuery.error,
                  isPending: focusQuery.isPending,
                },
              }}
            />
          )}
          {settingsTab === "storage" && canManageSettings && (
            <StoragePanel
              c={c}
              inset={inset}
              state={storageQuery.data}
              loading={storageQuery.isPending}
              loadError={storageQuery.error}
              save={(input) =>
                saveWorkStorage(input).then((next) => {
                  queryClient.setQueryData(["nucleus", "work-storage"], next);
                  return next;
                })
              }
            />
          )}
          {settingsTab === "github-accounts" && canManageGitHub && (
            <GitHubReviewerSettings c={c} inset={inset} />
          )}
          {settingsTab === "mcp-tokens" && canManageGitHub && (
            <McpTokensSettings c={c} inset={inset} />
          )}
          {settingsTab === "devices" && canManageSettings && (
            <DevicesSettings c={c} inset={inset} />
          )}
        </View>
      </View>
    </PopoverHost>
  );
}

export type StandaloneSettingsScreenProps = BoardSurfaceProps & {
  onBack: () => void;
  backLabel?: string;
};

/**
 * Standalone Settings layout for route mounts that own the full viewport or
 * panel (T3's web board and BB's board-panel Settings route). Paseo and BB's
 * host-owned `settingsSection` mount `QueueSettingsScreen` directly without
 * standalone framing or a Back control.
 */
export function StandaloneSettingsScreen({
  theme,
  layout,
  navigation,
  onBack,
  backLabel = "Back to board",
}: StandaloneSettingsScreenProps) {
  const c = theme.colors;
  const [width, setWidth] = useState(0);
  const compact = width > 0 ? width < 700 : layout.compact;
  const inset = compact ? space.md : space.lg;
  return (
    <View
      accessibilityLabel="Standalone Nucleus settings"
      onLayout={(event) => setWidth(event.nativeEvent.layout.width)}
      style={{
        flex: 1,
        width: "100%",
        minWidth: 0,
        minHeight: 0,
        backgroundColor: c.surface0,
        paddingHorizontal: inset,
        paddingTop: inset,
      }}
    >
      <View
        accessibilityLabel="Nucleus settings column"
        style={{
          flex: 1,
          width: "100%",
          maxWidth: 780,
          alignSelf: "center",
          minWidth: 0,
          minHeight: 0,
        }}
      >
        <View style={{ ...row, flexWrap: "nowrap", justifyContent: "flex-start" }}>
          <Button
            small
            c={c}
            icon="ChevronLeft"
            text="Back to board"
            label={backLabel}
            onPress={onBack}
          />
        </View>
        <QueueSettingsScreen theme={theme} layout={{ compact }} navigation={navigation} />
      </View>
    </View>
  );
}

/* ------------------------------------------------------------------------- */
/* Spec 052 / nucleus#934: one Profiles page for stored records and dispatch  */
/* ------------------------------------------------------------------------- */
