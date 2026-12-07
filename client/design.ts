/*
 * Design tokens for the board's shared React Native components. The scale is the
 * point: spacing 4/8/12/16/24/32, five type steps with line height at least 1.3,
 * and colour roles that map the host theme. Shared components read these instead
 * of literals. A new literal needs a reason in review (test/client-design-tokens
 * flags one). Values below the smallest spacing step use `space.xxs / 2`
 * rather than a new step: the scale stays six steps and the half step keeps
 * hairline padding and tight stacks at their drawn size.
 */
import type { BoardTheme } from "./shell/types";

export type Colors = BoardTheme["colors"];

export const space = { xxs: 4, xs: 8, sm: 12, md: 16, lg: 24, xl: 32 } as const;

export const type = {
  /** Captions, save status, counts and other metadata. */
  metadata: { fontSize: 12, lineHeight: 16 },
  /** Body text, muted text and control labels. */
  body: { fontSize: 14, lineHeight: 20 },
  /** Section headers. */
  section: { fontSize: 16, lineHeight: 22 },
  /** Page titles. */
  page: { fontSize: 20, lineHeight: 26 },
  /** The primary heading of a surface. */
  heading: { fontSize: 24, lineHeight: 32 },
} as const;

export const radius = { control: 8, card: 8, panel: 10, full: 999 } as const;

/**
 * The one control size (Tom, 2026-11-09: "make inputs sizing a bit more consistent").
 * Text inputs, select triggers, toggles and stepper buttons and numbers share its
 * height, horizontal padding, value font, radius and border width. `compact` is the
 * dense-row and table variant, from the same scale. Below `touchTarget`, a control's
 * pressable reach comes from `touchSlop`, never a taller box.
 */
export const control = {
  height: 36,
  paddingX: space.sm,
  text: type.body,
  radius: radius.control,
  border: 1,
  compact: { height: 28, paddingX: space.xs, text: type.metadata },
} as const;

/** Cool-to-warm usage-strip endpoints; separate from action and warning roles. */
export const usageStripColors = {
  cool: { red: 82, green: 182, blue: 209 },
  warm: { red: 224, green: 126, blue: 151 },
};

/** Interpolate the Profiles usage cue without reusing action or warning colors. */
export function usageStripColor(ratio: number): string {
  const position = Math.max(0, Math.min(1, ratio));
  const channel = (start: number, end: number) =>
    Math.round(start + (end - start) * position);
  return `rgb(${channel(usageStripColors.cool.red, usageStripColors.warm.red)}, ${channel(usageStripColors.cool.green, usageStripColors.warm.green)}, ${channel(usageStripColors.cool.blue, usageStripColors.warm.blue)})`;
}

/** The caption above any field, with or without a (?) beside it. */
export const caption = type.metadata;

/** The smallest touch target, in points, for any control. Compact visuals reach it with `touchSlop`. */
export const touchTarget = 44;

/**
 * The hit area that lifts a visual of `visible` points to the touch target, split
 * evenly around it. The visual keeps its size; only the responder grows.
 */
export function touchSlop(visible: number) {
  const slop = Math.max(0, (touchTarget - visible) / 2);
  return { top: slop, bottom: slop, left: slop, right: slop };
}

/**
 * The alphas the interaction and hairline roles derive from the theme foreground
 * (nucleus#1540). A foreground wash reads on any surface step in either theme, so
 * hover and selection work on the canvas, a section card or a raised control alike.
 */
export const wash = {
  hover: 0.06,
  selected: 0.1,
  hairline: 0.08,
  /** A status tint (warning, danger, accent) that replaces a toned card border. */
  tone: 0.1,
} as const;

/** Tom, 2026-12-05: prefer borderless soft surfaces to hairlines or blue
 * underlines for Board controls wherever contrast defines them clearly. */
export const pillWash = { rest: 0.045, hover: 0.08, selected: 0.145 } as const;

/**
 * The soft-pill fill for a Board control (nucleus#1864, #1909): the theme
 * foreground at the resting, hover or selected `pillWash` alpha. A foreground
 * wash reads on the canvas, a section card and a raised control alike, so one
 * control keeps the same pill wherever it sits.
 */
export function pillSurface(c: Colors, state: keyof typeof pillWash): string {
  return toneSurface(c.foreground, c.surface2, pillWash[state]);
}

export const navigationTextOpacity = { normal: 0.85, dimmed: 0.72 } as const;

/** T3's row labels use `text-secondary-label`; other hosts supply muted text. */
export function cardLabelColor(c: Colors): string {
  return c.foregroundLabel ?? c.foregroundMuted;
}

/** T3 nightly 0.1.12-nightly.20261124.5191: the regular sidebar title uses
 * `text-foreground/75` at rest and `text-foreground` on the active row.
 */
export function cardTitleColor(c: Colors, selected: boolean): string {
  return selected ? c.foreground : toneSurface(c.foreground, c.foreground, 0.75);
}

/**
 * The detail pane uses `canvas`. A host navigation shade fills both the header
 * and menu, and the list shares the canvas in that layout. Cards on the canvas
 * use `section`, and controls and cards on a section use `raised`.
 * Hover and selection default to foreground washes. `hairline` is the barely
 * visible edge for a floating surface or an otherwise
 * ambiguous boundary. `border` stays for editable fields only. Dark is the first
 * mapping; light derives from the same theme colours.
 */
export function roles(c: Colors) {
  const navigation = c.surfaceNavigation ?? c.surface0;
  return {
    canvas: c.surface0,
    header: navigation,
    navigation,
    list: c.surfaceNavigation === undefined ? c.surface1 : c.surface0,
    section: c.surface1,
    raised: c.surface2,
    hover: c.surfaceHover ?? toneSurface(c.foreground, c.surface2, wash.hover),
    selected: c.surfaceSelected ?? toneSurface(c.foreground, c.surface2, wash.selected),
    hairline: toneSurface(c.foreground, c.border, wash.hairline),
    /** Editable field edges (inputs, selects, checkboxes); never cards or panes. */
    border: c.border,
    foreground: c.foreground,
    muted: c.foregroundMuted,
    accent: c.accent,
    onAccent: c.accentForeground,
    success: c.statusSuccess,
    warning: c.statusWarning,
    danger: c.statusDanger,
    onDanger: c.surface0,
    /** Keyboard focus ring. Foreground rather than accent, so it stays visible on a selected accent button. */
    focus: c.foreground,
  } as const;
}

/**
 * The inbox row's fixed marks (nucleus#1515): the kind tile, the status dot and the
 * generated T3 project monogram beside the project name.
 */
export const cardRow = {
  tile: 28,
  tileIcon: 14,
  dot: 6,
  projectMark: {
    height: 16,
    maxWidth: 32,
    paddingX: 3,
    radius: 4,
    fontSize: 8,
  },
} as const;

/**
 * The Planning read view (nucleus#1531): the lane card's live-work bar, its aim clamp,
 * the width below which the Now, Next and Later columns stack, the lane page's side
 * column, and the tints the idle banner and the review segment derive from theme roles.
 */
export const planningRead = {
  bar: 6,
  aimLines: 3,
  pillHeight: 18,
  eyebrowTracking: 0.6,
  /** Three columns of at least ~260 points each, with their gaps. */
  columnsMin: 820,
  /** The lane page puts its side column beside the sections from this width. */
  sideMin: 760,
  side: 280,
  finishedMin: 200,
  dormantOpacity: 0.6,
  reviewAlpha: 0.55,
  bannerAlpha: 0.08,
} as const;

/**
 * The redesigned task detail surface (nucleus#1537): step bar, budget bar,
 * status and timeline dots, eyebrow tracking, attention tint alphas, and
 * responsive breakpoints for the Overview's people and stats grids.
 */
export const taskDetail = {
  maxWidth: 980,
  statusDot: 8,
  timelineDot: 9,
  timelineLine: 1,
  stepBarHeight: 4,
  compactStepBarHeight: 2,
  stepBarRadius: 2,
  budgetBarHeight: 5,
  severityWidth: 34,
  severityHeight: 18,
  eyebrowTracking: 0.6,
  attnAlpha: 0.08,
  severityAlpha: 0.14,
  kvLabelWidth: 160,
} as const;

/**
 * Sidebar-style hover for rows, cards and menu entries (nucleus#1528, #1540): the
 * hover role, dimmer than the selected role. Hover over a selected row keeps it.
 */
export function hoverSurface(c: Colors): string {
  return roles(c).hover;
}

/** The selected or active row, card and menu entry surface (nucleus#1540). */
export function selectedSurface(c: Colors): string {
  return roles(c).selected;
}

/**
 * A status card's fill (nucleus#1540): the tone at the `wash.tone` alpha instead of
 * a toned border, so a warning, danger or draft card reads by surface alone.
 */
export function toneWash(color: string | undefined, fallback: string): string {
  return toneSurface(color, fallback, wash.tone);
}

/** Overlay colours that are structure, not theme roles: the modal scrim and popover shadow. */
export const overlay = { scrim: "rgba(0,0,0,0.68)", shadow: "#000" } as const;

/**
 * Derive a low-alpha tint surface from a theme colour role (nucleus#1515 kind tiles).
 * Parses hex (`#rgb`, `#rrggbb`, `#rrggbbaa`) and `rgb()`/`rgba()` strings into `rgba(r, g, b, alpha)`,
 * falling back to `fallback` (typically `surface2`) when a host palette omits a role.
 */
export function toneSurface(
  color: string | undefined,
  fallback: string,
  alpha = 0.14,
): string {
  if (!color) return fallback;
  const trimmed = color.trim();
  const hex = trimmed.match(/^#([0-9a-f]{3}|[0-9a-f]{6}|[0-9a-f]{8})$/i)?.[1];
  if (hex) {
    const full =
      hex.length === 3
        ? hex
            .split("")
            .map((ch) => ch + ch)
            .join("")
        : hex.slice(0, 6);
    const r = Number.parseInt(full.slice(0, 2), 16);
    const g = Number.parseInt(full.slice(2, 4), 16);
    const b = Number.parseInt(full.slice(4, 6), 16);
    return `rgba(${r}, ${g}, ${b}, ${alpha})`;
  }
  const rgb = trimmed.match(
    /^rgba?\(\s*(\d{1,3})\s*,\s*(\d{1,3})\s*,\s*(\d{1,3})/i,
  );
  if (rgb) return `rgba(${rgb[1]}, ${rgb[2]}, ${rgb[3]}, ${alpha})`;
  return fallback;
}

/**
 * The Rust task timeline (Spec 071): the fixed bar row, the gap between round
 * segments, and the stripe width and count of a waiting segment's drift.
 */
export const rustTimeline = {
  barRow: 16,
  segmentGap: 3,
  stripe: 5,
  stripes: 40,
} as const;
