import { errorText } from "./error-text";
import { useEffect, useRef, useState } from "react";
import { ScrollView, Text, View, type ViewInstance } from "react-native";
import {
  Button,
  DropdownSelect,
  Field,
  HelpPopover,
  HelpTip,
  muted,
  row,
  type Colors,
} from "./controls";
import { space, type } from "./design";
import type { WorkStorageInput, WorkStorageState } from "../shared/schema/work-storage";

/** One class the Storage page edits: its resolved path, its settings key and what lives there. */
type StorageClass = {
  field: keyof NonNullable<WorkStorageState["defaults"]>;
  setting: string;
  noun: string;
  help: string;
};

const CLASSES: readonly StorageClass[] = [
  {
    field: "worktreesRoot",
    setting: "localWorkspaceRoot",
    noun: "Task worktrees",
    help: "Every local task workspace is allocated here, one directory per repository and task. Workspaces recorded under the retired queue/workspaces stay supported for continuation and cleanup.",
  },
  {
    field: "backupRoot",
    setting: "backupRoot",
    noun: "Database backups",
    help: "Nucleus writes and rotates its verified store snapshots here. Snapshots still in the retired queue/backups location are listed until you move or remove them.",
  },
  {
    field: "scratchRoot",
    setting: "scratchRoot",
    noun: "Run scratch",
    help: "Each run's own temporary directory lives here, so two concurrent runs never share a temp root.",
  },
  {
    field: "custodianRoot",
    setting: "custodianRoot",
    noun: "Custodian records",
    help: "The start and stop handshake files for a Barge lease custodian. They carry one live lease and are removed when it is returned; an in-flight lease keeps the paths it recorded, so a retired queue/barge-custodians directory is never read.",
  },
  {
    field: "logRoot",
    setting: "logRoot",
    noun: "Logs",
    help: "The engine's service and run logs.",
  },
  {
    field: "buildsRoot",
    setting: "buildsRoot",
    noun: "Build output",
    help: "Install and build output the engine writes.",
  },
];

/** The classes this engine reports. An engine without a class leaves it out. */
const classesOf = (state: WorkStorageState) =>
  CLASSES.filter(
    (item) =>
      state[item.field] !== undefined &&
      // The Rust engine's work root is its worktree root: one row, not two.
      !(state.home && item.field === "worktreesRoot" && state.worktreesRoot === state.workRoot),
  );

/** A class the engine reports but does not let Settings change. */
const fixed = (state: WorkStorageState, item: StorageClass) =>
  state.overrides[item.field] === undefined;

/** The empty draft means the portable default; a typed path overrides it. */
const draftOf = (state: WorkStorageState): Record<string, string> =>
  Object.fromEntries(
    classesOf(state).map((item) => [item.field, state.overrides[item.field] ?? ""]),
  );

function inventoryFreshnessNote(
  state: WorkStorageState | undefined,
  loadError: unknown,
): { alert: boolean; text: string } | null {
  if (loadError && state) {
    return {
      alert: true,
      text: `Backup inventory could not be refreshed: ${errorText(loadError)}`,
    };
  }
  const status = state?.inventoryStatus;
  if (!status) return null;
  if (status.state === "unavailable") {
    return {
      alert: true,
      text: status.error
        ? `Backup inventory could not be refreshed: ${status.error}`
        : "Backup inventory could not be refreshed.",
    };
  }
  if (status.state === "incomplete") {
    return {
      alert: false,
      text: "Backup inventory scan was incomplete; counts may be partial.",
    };
  }
  if (status.state === "stale") {
    return {
      alert: false,
      text:
        state?.backups || state?.configBackups
          ? "Backup inventory was not refreshed with this save; showing the previous check."
          : "Backup inventory was not refreshed with this save.",
    };
  }
  return null;
}

/** Storage edits saved path overrides and shows the roots in use by the service. */
export function StoragePanel({
  c,
  state,
  loading,
  loadError,
  save,
  inset,
}: {
  c: Colors;
  state: WorkStorageState | undefined;
  loading: boolean;
  loadError: unknown;
  /** Persist one save and answer with the placement now on disk. */
  save: (input: WorkStorageInput) => Promise<WorkStorageState>;
  inset: number;
}) {
  const [workRoot, setWorkRoot] = useState("");
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [failure, setFailure] = useState("");
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(false);
  const [helpOpen, setHelpOpen] = useState(false);
  const anchor = useRef<ViewInstance | null>(null);
  // The drafts are the values `settings.json` holds, never the resolved placement:
  // an environment override is shown as the effective path, not carried into a
  // field, so saving cannot make a variable's value durable.
  const loaded = useRef<WorkStorageState | undefined>(undefined);
  const [savedAt, setSavedAt] = useState<WorkStorageState | undefined>(undefined);
  // Holds the domain state acknowledged by a save until the parent supplies
  // a fresh `state` prop, so a standalone panel shows the committed write at once.
  const [acknowledged, setAcknowledged] = useState<{
    forState: WorkStorageState | undefined;
    next: WorkStorageState;
  } | null>(null);
  const shown = acknowledged && acknowledged.forState === state ? acknowledged.next : state;
  // Adopt `next` as the saved baseline. A field the operator has edited since
  // that baseline keeps its draft until a save includes it (`savedFields`) or
  // the operator edits it back, so a refresh or an unrelated save (placement)
  // never overwrites work in progress.
  function adopt(next: WorkStorageState, savedFields?: ReadonlySet<string>) {
    const baseline = loaded.current;
    loaded.current = next;
    setSavedAt(next);
    setWorkRoot((current) => {
      if (!baseline || savedFields?.has("workRoot")) return next.overrides.workRoot ?? "";
      return current !== (baseline.overrides.workRoot ?? "")
        ? current
        : (next.overrides.workRoot ?? "");
    });
    setDrafts((current) => {
      const merged = draftOf(next);
      if (!baseline) return merged;
      for (const item of classesOf(next)) {
        if (savedFields?.has(item.field) || !(item.field in baseline.overrides)) continue;
        const before = baseline.overrides[item.field] ?? "";
        if ((current[item.field] ?? "") !== before) merged[item.field] = current[item.field] ?? "";
      }
      return merged;
    });
  }
  useEffect(() => {
    if (!state) return;
    adopt(state);
  }, [state]);
  const dirty =
    savedAt !== undefined &&
    (workRoot !== (savedAt.overrides.workRoot ?? "") ||
      classesOf(savedAt).some(
        (item) => (drafts[item.field] ?? "") !== (savedAt.overrides[item.field] ?? ""),
      ));
  const invalid = CLASSES.find((item) => failure.includes(item.setting));
  const problem =
    failure ||
    (!shown && loadError ? `Couldn't load the storage paths: ${errorText(loadError)}` : null);
  const inventoryNote = inventoryFreshnessNote(shown, loadError);
  const workLabel = shown?.home ? "Worktrees" : "Work root";
  const placementHelp = shown?.placement
    ? "Placement sets the defaults for worktrees, scratch and build output. Internal uses the platform defaults. With Barge, each default comes from its storage class. "
    : "";
  const help =
    placementHelp +
    "Enter an absolute path to override a default. " +
    `Reset paths clears individual path overrides and keeps ${workLabel}.`;
  async function persist(input: WorkStorageInput) {
    setSaving(true);
    setFailure("");
    setSaved(false);
    try {
      const next = await save(input);
      let adopted = next;
      if (
        next.backups === undefined &&
        next.configBackups === undefined &&
        (shown?.backups !== undefined || shown?.configBackups !== undefined)
      ) {
        adopted = { ...next, inventoryStatus: next.inventoryStatus ?? { state: "stale" } };
        if (shown.backups) adopted.backups = shown.backups;
        if (shown.configBackups) adopted.configBackups = shown.configBackups;
      }
      adopt(adopted, new Set(Object.keys(input)));
      setAcknowledged({ forState: state, next: adopted });
      setSaved(true);
    } catch (error) {
      setFailure(errorText(error));
      throw error;
    } finally {
      setSaving(false);
    }
  }
  async function press() {
    const baseline = loaded.current;
    if (!baseline) return;
    const input: WorkStorageInput = {};
    // Only a field the operator changed is sent, so an untouched class keeps
    // whatever `settings.json` holds (including nothing at all).
    if (workRoot !== (baseline.overrides.workRoot ?? ""))
      input.workRoot = workRoot ? workRoot : null;
    for (const item of classesOf(baseline)) {
      if (fixed(baseline, item)) continue;
      const value = drafts[item.field] ?? "";
      if (value === (baseline.overrides[item.field] ?? "")) continue;
      input[item.field] = value ? value : null;
    }
    if (!Object.keys(input).length) return;
    await persist(input).catch(() => {});
  }
  async function reset() {
    const input: WorkStorageInput = {};
    const baseline = loaded.current;
    for (const item of baseline ? classesOf(baseline) : CLASSES)
      if (!baseline || !fixed(baseline, item)) input[item.field] = null;
    await persist(input).catch(() => {});
  }
  return (
    <ScrollView
      accessibilityLabel="Storage"
      style={{ flex: 1, minHeight: 0 }}
      contentContainerStyle={{
        gap: space.sm,
        paddingBottom: inset,
        width: "100%",
        maxWidth: 780,
      }}
    >
      <View ref={anchor} style={{ ...row, flexWrap: "nowrap" }}>
        <Text
          accessibilityRole="header"
          style={{
            color: c.foreground,
            fontSize: type.section.fontSize,
            fontWeight: "600",
          }}
        >
          Storage
        </Text>
        <HelpTip c={c} label="Storage" text={help} open={helpOpen} onOpenChange={setHelpOpen} />
        <View style={{ flex: 1 }} />
        <Button
          c={c}
          small
          text="Reset paths"
          disabled={saving || !shown}
          hint="Clear individual path overrides"
          onPress={() => void reset()}
        />
      </View>
      {helpOpen && <HelpPopover c={c} anchor={anchor} label="Storage" text={help} />}
      <Text style={muted(c)}>Changes apply when the Nucleus service next starts.</Text>
      {!shown && loading && <Text style={muted(c)}>Loading storage paths…</Text>}
      {problem && (
        <Text
          accessibilityRole="alert"
          selectable
          style={{
            color: c.statusWarning,
            fontSize: type.body.fontSize,
            lineHeight: type.body.lineHeight,
          }}
        >
          {problem}
        </Text>
      )}
      {shown && (
        <>
          <Field
            c={c}
            label={workLabel}
            value={workRoot}
            onChange={(value) => {
              setWorkRoot(value);
              setSaved(false);
            }}
            placeholder={shown.workRoot}
            disabled={saving}
            invalid={failure.includes("workRoot")}
            detail={
              shown.home
                ? `In force: ${shown.workRoot}`
                : `The volume mount every other path sits inside · in force now: ${shown.workRoot}`
            }
          />
          {classesOf(shown).map((item) => {
            const stored = shown.overrides[item.field];
            const fallback = shown.defaults?.[item.field];
            const inForce = fallback !== undefined && shown[item.field] !== (stored ?? fallback);
            return (
              <Field
                key={item.field}
                c={c}
                label={item.noun}
                value={drafts[item.field] ?? ""}
                onChange={(value) => {
                  setDrafts((current) => ({ ...current, [item.field]: value }));
                  setSaved(false);
                }}
                placeholder={shown[item.field]}
                disabled={saving || fixed(shown, item)}
                invalid={invalid === item}
                detail={
                  fallback === undefined
                    ? `In force: ${shown[item.field]}`
                    : `Default: ${fallback}${inForce ? ` · environment override in force: ${shown[item.field]}` : ""}`
                }
              />
            );
          })}
          <View style={{ ...row, flexWrap: "nowrap", marginTop: space.xxs }}>
            <Button
              c={c}
              text={saving ? "Saving…" : "Save paths"}
              disabled={saving || !dirty}
              hint={dirty ? "Validate and save these paths" : "No path has changed"}
              onPress={() => void press()}
            />
            {saved && <Text style={muted(c)}>Saved. Applies on the next service start.</Text>}
          </View>
          {shown.placement && (
            <DropdownSelect
              c={c}
              label="Placement"
              value={shown.placement}
              disabled={saving}
              options={[
                { value: "internal", label: "Internal" },
                { value: "barge", label: "Barge" },
              ]}
              onChange={(value) =>
                void persist({ placement: value === "barge" ? "barge" : "internal" }).catch(
                  () => {},
                )
              }
            />
          )}
          {(shown.activePlacement || shown.home) && (
            <Text style={muted(c)} accessibilityLabel="Placement in force">
              {[
                shown.activePlacement
                  ? `In force: ${shown.activePlacement === "barge" ? "Barge" : "Internal"}`
                  : null,
                shown.home ? `home ${shown.home}` : null,
              ]
                .filter(Boolean)
                .join(" · ")}
            </Text>
          )}
          {(
            [
              ["Database backups", shown.backups, "24 six-hourly · 14 daily · 8 weekly"],
              [
                "Configuration backups",
                shown.configBackups,
                shown.retention
                  ? `keeps the newest ${shown.retention.keepNewest}${shown.retention.maxAgeDays === null ? "" : `, up to ${shown.retention.maxAgeDays} days old`}`
                  : null,
              ],
            ] as const
          ).map(
            ([label, copies, policy]) =>
              copies && (
                <Text key={label} style={muted(c)} accessibilityLabel={label}>
                  {[
                    `${label}: ${copies.verified} verified`,
                    copies.newestAt && `newest ${copies.newestAt}`,
                    copies.issues ? `${copies.issues} could not be verified` : null,
                    policy,
                  ]
                    .filter(Boolean)
                    .join(" · ")}
                </Text>
              ),
          )}
          {inventoryNote && (
            <Text
              accessibilityRole={inventoryNote.alert ? "alert" : undefined}
              accessibilityLabel="Backup inventory freshness"
              selectable={inventoryNote.alert}
              style={
                inventoryNote.alert
                  ? {
                      color: c.statusWarning,
                      fontSize: type.body.fontSize,
                      lineHeight: type.body.lineHeight,
                    }
                  : muted(c)
              }
            >
              {inventoryNote.text}
            </Text>
          )}
        </>
      )}
    </ScrollView>
  );
}
