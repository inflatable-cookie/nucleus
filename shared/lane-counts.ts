import type { LaneView } from "./schema/lanes";

/**
 * Why a lane's task counts are not known: the engine task list is still loading, or its
 * read failed with nothing kept. The plan read carries no counts of its own, so the board
 * joins them from that list and marks an unread list here (nucleus#2105).
 */
export type LaneCountsUnavailable = "loading" | "error";

/** A lane on the board, with its counts joined from the engine task list. */
export type BoardLaneView = LaneView & { countsUnavailable?: LaneCountsUnavailable };

/** What every view says in place of a count it does not have. */
export const LANE_COUNTS_MISSING_WORDS: Record<LaneCountsUnavailable, string> = {
  loading: "Loading task counts",
  error: "Task counts unavailable",
};

/** Live tasks across every phase. */
const laneLiveTaskCount = (lane: Pick<LaneView, "liveByPhase">) =>
  Object.values(lane.liveByPhase).reduce((sum, count) => sum + count, 0);

/**
 * A lane's task counts, or why they are missing. Every view reads its numbers through
 * this, so a zero can only come from a complete task list: an unread one names its
 * loading or failed read instead of printing a count.
 */
export type LaneCounts =
  | { known: true; live: number; finished: number }
  | { known: false; unavailable: LaneCountsUnavailable };

export function laneCounts(
  lane: Pick<LaneView, "liveByPhase" | "terminalCount"> & {
    countsUnavailable?: LaneCountsUnavailable;
  },
): LaneCounts {
  const unavailable = lane.countsUnavailable;
  if (unavailable) return { known: false, unavailable };
  return { known: true, live: laneLiveTaskCount(lane), finished: lane.terminalCount };
}
