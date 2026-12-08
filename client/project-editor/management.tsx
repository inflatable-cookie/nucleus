import React from "react";
import { Pressable, Text, View } from "react-native";
import { Icon } from "../shell";
import { Button, DropdownSelect, row, type Colors } from "../controls";
import { radius, roles, space, touchTarget, type } from "../design";
import {
  identityOf,
  implicitRepositories,
  repositoryLabel,
  type ProjectRepository,
} from "../project-helpers";
import type { Project, ProjectSettingsRow } from "../../shared/board-contracts";
import { RepositoryFields } from "./repository-fields";

/**
 * [+]: every repository registered in another project. Picking one asks how to
 * move it here (nucleus#969); the move is the one change the Rust engine
 * accepts, because repositories register on a planner's first dispatch and
 * `project.upsert` cannot add one. An unregistered `owner/name` is therefore
 * never offered.
 */
export function AddRepository({
  c,
  rows,
  projectKey,
  members,
  disabled,
  onMove,
}: {
  c: Colors;
  rows: readonly ProjectSettingsRow[];
  projectKey: string;
  members: readonly ProjectRepository[];
  disabled: boolean;
  onMove: (repo: ProjectRepository, source: Project) => void;
}) {
  const absent = (repo: ProjectRepository) =>
    !members.some((member) => identityOf(member) === identityOf(repo));
  // A repository still in its implicit project is named by the repository
  // alone; any other source project is named beside it.
  const implicitIds = new Set(implicitRepositories(rows).map(identityOf));
  const candidates = rows
    .filter((entry) => entry.project.key !== projectKey)
    .flatMap((entry) =>
      entry.project.repositories.filter(absent).map((repo) => ({ repo, source: entry.project })),
    )
    .sort((a, b) =>
      repositoryLabel(a.repo).localeCompare(repositoryLabel(b.repo), undefined, {
        sensitivity: "base",
      }),
    );
  const choose = (value: string) => {
    const moved = candidates.find(
      (candidate) => `${candidate.source.key}\0${identityOf(candidate.repo)}` === value,
    );
    if (moved) onMove(moved.repo, moved.source);
  };
  return (
    <View style={{ alignItems: "flex-end", gap: space.xs, flexShrink: 1 }}>
      <DropdownSelect
        compact
        c={c}
        label="Add repository"
        value=""
        placeholder="+"
        minWidth={52}
        disabled={disabled}
        options={candidates.map(({ repo, source }) => ({
          value: `${source.key}\0${identityOf(repo)}`,
          label: implicitIds.has(identityOf(repo))
            ? repositoryLabel(repo)
            : `${repositoryLabel(repo)} · ${source.name}`,
        }))}
        onChange={choose}
      />
    </View>
  );
}

/**
 * One repository: a one-line row (`owner/name`, ★ on the primary). With one
 * repository its settings show inline; with several one opens at a time and holds
 * ★ to make it primary and ✕ to remove it (Separate project or Remove from Nucleus;
 * the primary can't go until ★ moves).
 */
export function RepositoryBlock({
  c,
  repo,
  primary,
  single,
  open,
  base,
  onToggle,
}: {
  c: Colors;
  repo: ProjectRepository;
  primary: boolean;
  single: boolean;
  open: boolean;
  base: string | null | undefined;
  onToggle: () => void;
}) {
  const r = roles(c);
  const label = repositoryLabel(repo);
  const title = (
    <>
      <Text
        numberOfLines={1}
        style={{
          color: r.foreground,
          fontSize: type.body.fontSize,
          lineHeight: type.body.lineHeight,
          fontWeight: "600",
          flexShrink: 1,
          minWidth: 0,
        }}
      >
        {label}
      </Text>
      {primary && <Icon name="Star" size={14} color={r.accent} />}
    </>
  );
  return (
    <View
      style={{
        gap: space.sm,
        ...(single
          ? {}
          : {
              borderRadius: radius.card,
              backgroundColor: open ? r.section : "transparent",
              paddingHorizontal: space.sm,
              paddingBottom: open ? space.sm : 0,
            }),
      }}
    >
      {single ? (
        <View
          accessibilityLabel={`${label}${primary ? ", primary" : ""}`}
          style={{
            flexDirection: "row",
            alignItems: "center",
            gap: space.xs,
            minHeight: touchTarget,
          }}
        >
          {title}
        </View>
      ) : (
        <Pressable
          accessibilityRole="button"
          accessibilityLabel={`${label}${primary ? ", primary" : ""}`}
          accessibilityState={{ expanded: open }}
          onPress={onToggle}
          style={{
            flexDirection: "row",
            alignItems: "center",
            gap: space.xs,
            minHeight: touchTarget,
          }}
        >
          {title}
          <View style={{ flex: 1 }} />
          <Icon name={open ? "ChevronDown" : "ChevronRight"} size={16} color={r.muted} />
        </Pressable>
      )}
      {open && <RepositoryFields c={c} label={label} base={base} />}
    </View>
  );
}

const note = { fontSize: type.metadata.fontSize, lineHeight: type.metadata.lineHeight };

/**
 * Add repository picked a repository of another project (nucleus#969): it moves here
 * in one server step, and the project it leaves keeps its name and other repositories.
 */
export function MoveRepositoryConfirm({
  c,
  repo,
  source,
  target,
  onMoveRepository,
  onCancel,
}: {
  c: Colors;
  repo: ProjectRepository;
  source: Project;
  target: string;
  onMoveRepository: () => void;
  onCancel: () => void;
}) {
  const r = roles(c);
  const label = repositoryLabel(repo);
  return (
    <View
      accessibilityRole="alert"
      accessibilityLabel={`Add ${label} from ${source.name}`}
      style={{ gap: space.xs }}
    >
      <Text style={{ color: r.warning, ...note }}>
        {`Move ${label} from ${source.name} to ${target}?`}
      </Text>
      <View style={row}>
        <Button
          small
          c={c}
          text="Move repository"
          label={`Move ${label} into ${target}`}
          onPress={onMoveRepository}
        />
        <Button small c={c} text="Cancel" label={`Cancel moving ${label}`} onPress={onCancel} />
      </View>
    </View>
  );
}
