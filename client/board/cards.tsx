import React, { useState } from "react";
import { Pressable, Text, View } from "react-native";
import { Icon } from "../shell";
import { StateWash, row, useCardFill, type Colors } from "../controls";
import type { DecisionView } from "../../shared/board-contracts";
import { decisionAge } from "../../shared/pipeline-board";
import { UNKNOWN_ASKER_LABEL, decisionProjectLabel } from "../../shared/decision-project";
import {
  generatedProjectBadge,
  isDarkSurface,
  projectBadgeWebStyle,
  type ProjectBadge,
} from "../../shared/t3/project-badge";
import { plainCardText } from "./plain-text";
import { useTick } from "../use-tick";
import {
  cardLabelColor,
  cardRow,
  cardTitleColor,
  hoverSurface,
  roles,
  selectedSurface,
  space,
  radius,
  toneSurface,
  type as typeScale,
} from "../design";
import { useFocusVisible } from "../focus-modality";

/**
 * Spec 026 row 12a: the single card component for the inbox board. Every card is
 * the same three-line row (Tom, 2026-11-21, nucleus#1515): a kind tile, a meta
 * line (reference or kind, project, age), a one-line title, and one
 * status line — a coloured dot, the state in plain words and the single most
 * useful detail. Flags appear only for exceptions; buttons only where the card is
 * the action (hold and drained-lane prompts). Routing, host identity, profiles
 * and attempt counts live in the detail pane.
 */
/**
 * How a board card draws its frame. The inbox list (Tom, 2026-11-22) draws every
 * card as a sidebar-style row: no dividers or borders at rest, a dimmed hover
 * (and keyboard-focus) background, and the selected surface when open; the
 * content and actions are the card's own either way.
 */
export type BoardCardVariant = "card" | "row";
export const BoardCardVariantContext = React.createContext<BoardCardVariant>("card");

/** What a card is. Each kind has one fixed tile icon and colour; phase never changes it. */
export type CardKind = "task" | "decision" | "hold" | "lane" | "lead" | "papercut";
/** A status or tile tone, read from the theme's colour roles. */
export type CardTone = "accent" | "success" | "warning" | "danger" | "muted";

const KIND_TILES: Record<CardKind, { icon: string; tone: CardTone }> = {
  task: { icon: "ListChecks", tone: "accent" },
  decision: { icon: "CircleHelp", tone: "warning" },
  hold: { icon: "CirclePause", tone: "warning" },
  lane: { icon: "Layers", tone: "accent" },
  // Papercut red, Lead green: the badge-colour rule's kind distinction (Spec 026).
  lead: { icon: "Lightbulb", tone: "success" },
  papercut: { icon: "Scissors", tone: "danger" },
};

/** The status line of a row: a dot in `tone`, the state in words and one detail. */
export type CardStatus = {
  tone: CardTone;
  state: string;
  detail?: string | null;
  /** The status line's own accessible name, when it carries more than it shows (a wait's owner and next action). */
  a11y?: string;
};

function toneColor(tone: CardTone, c: Colors): string {
  const r = roles(c);
  if (tone === "muted") return r.muted;
  return (
    (tone === "accent"
      ? r.accent
      : tone === "success"
        ? r.success
        : tone === "warning"
          ? r.warning
          : r.danger) ?? r.accent
  );
}

function setNativeTitle(node: unknown, title: string | null | undefined) {
  // React Native Web does not forward the browser's title attribute.
  if (typeof HTMLElement === "undefined" || !(node instanceof HTMLElement)) return;
  if (title) node.title = title;
  else node.removeAttribute("title");
}

/**
 * The kind tile: one icon per kind on its tone at low alpha. Decorative; the row's label names the kind.
 * A dispatched lead or papercut (nucleus#2031) swaps the kind icon for the muted Play icon.
 */
export function KindTile({
  kind,
  dispatched = false,
  c,
}: {
  kind: CardKind;
  dispatched?: boolean;
  c: Colors;
}) {
  const tile = KIND_TILES[kind];
  const color = toneColor(dispatched ? "muted" : tile.tone, c);
  return (
    <View
      accessibilityElementsHidden
      importantForAccessibility="no"
      style={{
        width: cardRow.tile,
        height: cardRow.tile,
        borderRadius: radius.control,
        alignItems: "center",
        justifyContent: "center",
        backgroundColor: toneSurface(color, c.surface2),
        flexShrink: 0,
      }}
    >
      <Icon name={dispatched ? "Play" : tile.icon} size={cardRow.tileIcon} color={color} />
    </View>
  );
}

/** The project on a row's meta line: the T3 project badge when matched, otherwise the folder icon. */
export function CardProject({
  name,
  projectKey,
  badge = null,
  c,
}: {
  name: string;
  projectKey?: string;
  badge?: ProjectBadge | null;
  c: Colors;
}) {
  const color = cardLabelColor(c);
  // A decision with no project label has no name to read initials from; its key stands in.
  const mark =
    badge ?? (projectKey ? generatedProjectBadge((name ?? "").trim() || projectKey) : null);
  return (
    <>
      {mark ? (
        <ProjectBadgeMark badge={mark} c={c} />
      ) : (
        <Icon name="Folder" size={12} color={color} />
      )}
      <Text
        numberOfLines={1}
        ellipsizeMode="tail"
        style={{
          color,
          fontSize: typeScale.metadata.fontSize,
          lineHeight: typeScale.metadata.lineHeight,
          flexShrink: 1,
        }}
      >
        {plainCardText(name)}
      </Text>
    </>
  );
}

/** The row's status line, one line: dot, state, then ` · detail`. */
export function StatusLine({
  status,
  c,
  stateOnly = false,
}: {
  status: CardStatus;
  c: Colors;
  stateOnly?: boolean;
}) {
  const labelColor = cardLabelColor(c);
  const color = status.tone === "muted" ? labelColor : toneColor(status.tone, c);
  return (
    <View
      ref={
        stateOnly
          ? (node) => setNativeTitle(node, status.detail && plainCardText(status.detail))
          : undefined
      }
      accessible={Boolean(status.a11y)}
      accessibilityLabel={status.a11y ? plainCardText(status.a11y) : undefined}
      style={{
        flexDirection: "row",
        alignItems: "center",
        gap: space.xs,
        minWidth: 0,
      }}
    >
      <View
        style={{
          width: cardRow.dot,
          height: cardRow.dot,
          borderRadius: radius.full,
          backgroundColor: color,
          flexShrink: 0,
        }}
      />
      <Text
        numberOfLines={1}
        ellipsizeMode="tail"
        style={{
          flex: 1,
          minWidth: 0,
          fontSize: typeScale.metadata.fontSize,
          lineHeight: typeScale.metadata.lineHeight,
          color: labelColor,
        }}
      >
        <Text
          style={{
            color,
            fontWeight: "400",
          }}
        >
          {plainCardText(status.state)}
        </Text>
        {!stateOnly && status.detail ? ` · ${plainCardText(status.detail)}` : ""}
      </Text>
    </View>
  );
}

/** The status as a row's accessible label reads it: `Status: <state> · <detail>`, identifiers sanitized. */
export function statusLabel(status: CardStatus): string {
  return plainCardText(`Status: ${status.state}${status.detail ? ` · ${status.detail}` : ""}`);
}

export const BoardCard = React.memo(function BoardCard({
  label,
  onPress,
  selected,
  parked = false,
  dispatched = false,
  c,
  board = true,
  kind,
  meta,
  project,
  age,
  title,
  status,
  progress,
  flags,
  actions,
}: {
  /**
   * The row's accessible name, used as given: the caller keeps the record's own title
   * and sanitizes only operational wording (`plainCardText`), so a title is announced
   * exactly as written.
   */
  label: string;
  onPress: () => void;
  selected: boolean;
  parked?: boolean;
  /** Nucleus#2031: a dispatched lead or papercut reads muted (title and kind tile). */
  dispatched?: boolean;
  c: Colors;
  board?: boolean;
  /** The kind tile; the list's own loading and retry rows have none. */
  kind?: CardKind;
  /** Line 1's lead: the task reference, otherwise the kind in words. */
  meta?: string | null;
  /** Line 1's project: badge or folder, then the name (`CardProject`). */
  project?: React.ReactNode;
  /** Line 1's age, right-aligned, when the record carries a time. */
  age?: string | null;
  /** The record's own title, drawn as written (the caller sanitizes operational titles). */
  title: string;
  status?: CardStatus | null;
  /** The task timeline bars below the card body. */
  progress?: React.ReactNode;
  /** Exceptions only (holds, parked, budget, the PR); a normal task has none. */
  flags?: React.ReactNode;
  /**
   * The card's own controls, drawn inside the row's frame below its content
   * (nucleus#1511). They sit outside the row's press target, so a press on a
   * control never also opens the record; other cards keep no controls at all.
   */
  actions?: React.ReactNode;
}) {
  const variant = React.useContext(BoardCardVariantContext);
  const hasMeta = Boolean(meta || project || age);
  const content = (
    <View pointerEvents="box-none" style={{ flex: 1, minWidth: 0, gap: space.xxs }}>
      {hasMeta && (
        <View
          pointerEvents="none"
          style={{
            flexDirection: "row",
            alignItems: "center",
            gap: space.xxs,
            minWidth: 0,
          }}
        >
          {meta ? (
            <Text
              numberOfLines={1}
              style={{
                color: cardLabelColor(c),
                fontSize: typeScale.metadata.fontSize,
                lineHeight: typeScale.metadata.lineHeight,
                fontWeight: "400",
                flexShrink: 0,
                marginRight: space.xxs,
              }}
            >
              {plainCardText(meta)}
            </Text>
          ) : null}
          {project ? (
            // The project group shrinks and clips as one unit, so the age keeps its place.
            <View
              style={{
                flexDirection: "row",
                alignItems: "center",
                gap: space.xxs,
                flexShrink: 1,
                minWidth: 0,
                overflow: "hidden",
              }}
            >
              {project}
            </View>
          ) : null}
          <View style={{ flex: 1 }} />
          {age ? (
            <Text
              numberOfLines={1}
              style={{
                color: cardLabelColor(c),
                fontSize: typeScale.metadata.fontSize,
                lineHeight: typeScale.metadata.lineHeight,
                flexShrink: 0,
              }}
            >
              {age}
            </Text>
          ) : null}
        </View>
      )}
      <Text
        ref={(node) => setNativeTitle(node, title)}
        numberOfLines={1}
        ellipsizeMode="tail"
        style={{
          color: dispatched ? cardLabelColor(c) : cardTitleColor(c, selected),
          fontWeight: "400",
          fontSize: typeScale.body.fontSize,
          lineHeight: typeScale.body.lineHeight,
        }}
      >
        {title}
      </Text>
      {status ? (
        <View>
          <StatusLine
            status={status}
            c={c}
            stateOnly={kind === "task" || kind === "lead" || kind === "papercut"}
          />
        </View>
      ) : null}
    </View>
  );
  const body = (
    <View
      style={{
        flexDirection: "row",
        alignItems: "flex-start",
        gap: space.sm,
        ...(parked ? { filter: "grayscale(1)", opacity: 0.75 } : {}),
      }}
    >
      {kind ? <KindTile kind={kind} dispatched={dispatched} c={c} /> : null}
      {content}
    </View>
  );
  // Sidebar-style hover and keyboard focus (nucleus#1528): a dimmed background
  // while hovered or keyboard-focused, the selected surface when the record is
  // open. Hover over a selected row keeps the selected background.
  const [hovered, setHovered] = useState(false);
  const focus = useFocusVisible();
  const highlighted = hovered || focus.visible;
  const cardFill = useCardFill(c);
  // Flags and buttons line up under the content, past the tile.
  const actionInset = kind ? cardRow.tile + space.sm : 0;
  // The flags sit outside the row's press target, like its buttons, so the PR link is
  // never nested inside the task's button: each is its own focusable control.
  const flagsRow = flags ? (
    <View
      style={{
        ...row,
        gap: space.xxs,
        flexWrap: "wrap",
      }}
    >
      {flags}
    </View>
  ) : null;
  const below = Boolean(flags) || actions !== undefined;
  // A row keeps its highlight inset from the list edges, so the hover and
  // selected backgrounds read with padding around the content; spacing alone
  // separates rows. A card's own flags and controls land inside the row.
  if (variant === "row")
    return (
      <View
        style={{
          marginHorizontal: space.xs,
          borderRadius: radius.control,
          backgroundColor: selected
            ? selectedSurface(c)
            : highlighted
              ? hoverSurface(c)
              : "transparent",
        }}
      >
        <Pressable
          accessibilityRole="button"
          accessibilityLabel={label}
          accessibilityState={{ selected }}
          onPress={onPress}
          onHoverIn={() => setHovered(true)}
          onHoverOut={() => setHovered(false)}
          onFocus={focus.onFocus}
          onBlur={focus.onBlur}
          style={{
            paddingHorizontal: space.md,
            paddingTop: space.sm,
            paddingBottom: below ? space.xxs : space.sm,
          }}
        >
          {body}
        </Pressable>
        {below && (
          <View
            style={{
              gap: space.xs,
              paddingLeft: space.md + actionInset,
              paddingRight: space.md,
              paddingBottom: space.sm,
            }}
          >
            {flagsRow}
            {actions}
          </View>
        )}
        {progress && (
          <View
            style={{
              paddingLeft: space.md + actionInset,
              paddingRight: space.md,
              paddingBottom: space.sm,
            }}
          >
            {progress}
          </View>
        )}
      </View>
    );
  // A card rests on the next surface step with no border; hover and selection are
  // washes over that fill (nucleus#1540).
  return (
    <View
      style={{
        gap: space.xs,
        padding: board ? space.sm : space.md,
        borderRadius: radius.card,
        backgroundColor: cardFill,
      }}
    >
      <StateWash
        c={c}
        hovered={highlighted}
        selected={Boolean(selected)}
        corners={{ borderRadius: radius.card }}
      />
      <Pressable
        accessibilityRole="button"
        accessibilityLabel={label}
        accessibilityState={{ selected }}
        onPress={onPress}
        onHoverIn={() => setHovered(true)}
        onHoverOut={() => setHovered(false)}
        onFocus={focus.onFocus}
        onBlur={focus.onBlur}
      >
        {body}
      </Pressable>
      {below && (
        <View style={{ gap: space.xs, paddingLeft: actionInset }}>
          {flagsRow}
          {actions}
        </View>
      )}
      {progress && <View style={{ paddingLeft: actionInset }}>{progress}</View>}
    </View>
  );
});
/**
 * The generated T3 project badge on a card's project line (nucleus#1450). It is drawn in
 * the T3 renderer's colours for the surface's mode and is decorative: the project name
 * beside it is the label.
 */
export function ProjectBadgeMark({ badge, c }: { badge: ProjectBadge; c: Colors }) {
  // A Text box in converted sRGB: react-native-web drops the pinned `oklch()` text
  // and the `color-mix()` tint through its normalizeColor, so the boundary converts
  // the assigned palette entry to rgb and the same entry at 14% alpha (nucleus#1487).
  const { color, backgroundColor } = projectBadgeWebStyle(badge, isDarkSurface(c.surface0));
  return (
    <Text
      numberOfLines={1}
      accessibilityElementsHidden
      importantForAccessibility="no"
      style={{
        color,
        backgroundColor,
        minWidth: cardRow.projectMark.height,
        maxWidth: cardRow.projectMark.maxWidth,
        height: cardRow.projectMark.height,
        paddingHorizontal: cardRow.projectMark.paddingX,
        borderRadius: cardRow.projectMark.radius,
        overflow: "hidden",
        textAlign: "center",
        lineHeight: cardRow.projectMark.height,
        fontFamily: "monospace",
        fontSize: cardRow.projectMark.fontSize,
        fontWeight: "700",
      }}
    >
      {badge.monogram}
    </Text>
  );
}

/**
 * A decision's choices with the recommended one first, for the decision detail.
 */
export function decisionChoicePresentation(decision: DecisionView) {
  const raw =
    decision.choices ?? decision.options.slice(0, 3).map((label) => ({ label, consequence: "" }));
  const identified = raw.some((choice) => "id" in choice);
  const recommended =
    decision.recommended ??
    raw.find((choice) => /\s*\(recommended\)\s*$/i.test(choice.label))?.label;
  const first = raw.find((choice) => choice.label === recommended);
  const ordered = first ? [first, ...raw.filter((choice) => choice !== first)] : raw;
  const labelCounts = new Map<string, number>();
  for (const { label } of raw) {
    const visible = label.replace(/\s*\(recommended\)\s*$/i, "").trim();
    labelCounts.set(visible, (labelCounts.get(visible) ?? 0) + 1);
  }
  return {
    identified,
    choices: ordered.map((choice) => {
      const optionId = "id" in choice && typeof choice.id === "string" ? choice.id : null;
      const visible = choice.label.replace(/\s*\(recommended\)\s*$/i, "").trim();
      const displayLabel =
        optionId && (labelCounts.get(visible) ?? 0) > 1 ? `${visible} (${optionId})` : visible;
      return {
        ...choice,
        optionId,
        displayLabel,
      };
    }),
    recommended,
  };
}
/**
 * Spec 032: an agent's open decision. The row carries the question, the project,
 * the age and who asked; the choices, the recommendation and the links are in the
 * decision's detail, where it is answered or withdrawn.
 */
export const DecisionCard = React.memo(function DecisionCard({
  decision,
  selected,
  onPress,
  c,
  board = true,
  projectBadge = null,
  projectLabel,
  projectKey,
}: {
  decision: DecisionView;
  selected: boolean;
  onPress: () => void;
  c: Colors;
  board?: boolean;
  /** The asking repository's T3 project badge, when matched. */
  projectBadge?: ProjectBadge | null;
  /** The asking project's display name from the board's project lookup. */
  projectLabel?: string;
  projectKey?: string;
}) {
  useTick(30_000);
  const headline = decision.headline ?? decision.question;
  // Task 1183: the row names who asked — the task reference and role, or the
  // planner or agent name — never a bare agent or thread ID.
  const asker = decision.askerLabel ?? UNKNOWN_ASKER_LABEL;
  const overtaken = (decision.overtakenBy?.length ?? 0) > 0;
  const status: CardStatus = overtaken
    ? {
        tone: "muted",
        state: "Probably overtaken",
        detail: `asked by ${asker}`,
      }
    : decision.stale
      ? { tone: "warning", state: "Stale", detail: `asked by ${asker}` }
      : { tone: "warning", state: "Your answer", detail: `asked by ${asker}` };
  return (
    <BoardCard
      // An agent-written question is operational text: identifiers are sanitized in it.
      label={plainCardText(`Decision: ${headline}, ${statusLabel(status)}`)}
      onPress={onPress}
      selected={selected}
      c={c}
      board={board}
      kind="decision"
      meta="Decision"
      project={
        <CardProject
          name={projectLabel ?? decisionProjectLabel(decision)}
          badge={projectBadge}
          projectKey={projectKey}
          c={c}
        />
      }
      age={decisionAge(decision.createdAt)}
      title={plainCardText(headline)}
      status={status}
    />
  );
});
