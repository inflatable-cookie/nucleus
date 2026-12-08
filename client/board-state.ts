import {
  replaceEqualDeep,
  useQuery,
  useQueryClient,
  type QueryClient,
} from "@tanstack/react-query";
import { useRpc } from "./shell";
import * as api from "../shared/board-contracts";
import {
  isUnchangedBoard,
  type PlanningRevisions,
  type UiBoard,
  type UiQueueState,
  type UnchangedBoard,
} from "../shared/board-contracts";

/** The board projection shared by all observable surfaces. */
export const BOARD_STATE_KEY = ["nucleus", "state"] as const;

export type RetainedBoard = UiQueueState & {
  revision: number;
  planning?: PlanningRevisions;
};

export interface BoardTransitionOptions {
  /**
   * Allow a lower-revision full projection after a board service replacement.
   */
  allowReplacement?: boolean;
}

export interface BoardReadTicket {
  revision: number | undefined;
  epoch: number;
}

interface BoardCacheState {
  commitEpoch: number;
  lastGuard: {
    expectedPrev: UiBoard | undefined;
    committed: UiBoard;
  } | null;
}

const boardCacheStates = new WeakMap<QueryClient, BoardCacheState>();

function cacheStateOf(queryClient: QueryClient): BoardCacheState {
  let state = boardCacheStates.get(queryClient);
  if (!state) {
    state = {
      commitEpoch: 0,
      lastGuard: null,
    };
    boardCacheStates.set(queryClient, state);
  }
  return state;
}

function mergeAckCounters(
  retained: RetainedBoard,
  ack: UnchangedBoard,
): RetainedBoard {
  return {
    ...retained,
    connected: ack.connected,
    paused: ack.paused,
    dispatchHeld: ack.dispatchHeld,
    drained: ack.drained ?? retained.drained,
    boundRuns: ack.boundRuns ?? retained.boundRuns,
    quiet: ack.quiet,
    activeWorkers: ack.activeWorkers,
    unsettled: ack.unsettled,
    occupiedSlots: ack.occupiedSlots ?? retained.occupiedSlots,
    stoppedThreads: ack.stoppedThreads,
    resumedThreads: ack.resumedThreads,
    error: ack.error,
  };
}

/**
 * One board read replaces or merges into the retained projection: a complete
 * projection replaces it when its revision is at least as new (or when server
 * replacement is explicitly allowed), while the bounded acknowledgement merges
 * its global counters only into a retained projection of the exact same
 * revision. The merge happens in query state, so every observing surface sees
 * it. The paused-stop counters ride the ack because an episode reset moves them
 * without a board revision (Queue #650).
 */
export function nextBoardState(
  retained: UiBoard | undefined,
  response: UiBoard,
  options: BoardTransitionOptions = {},
): UiBoard {
  if (!retained) return response;
  if (isUnchangedBoard(response)) {
    if (isUnchangedBoard(retained)) {
      return response.revision < retained.revision ? retained : response;
    }
    return response.revision === retained.revision
      ? mergeAckCounters(retained, response)
      : retained;
  }
  return options.allowReplacement || response.revision >= retained.revision
    ? response
    : retained;
}

/**
 * Snapshot the board revision and cache commit epoch before an async RPC read
 * starts so commit time can detect updates that landed while awaiting.
 */
export function beginBoardRead(queryClient: QueryClient): BoardReadTicket {
  const cached = queryClient.getQueryData<UiBoard>(BOARD_STATE_KEY);
  const retained = cached && !isUnchangedBoard(cached) ? cached : undefined;
  return {
    revision: retained?.revision,
    epoch: cacheStateOf(queryClient).commitEpoch,
  };
}

/**
 * Commit a completed RPC board response against the latest cache state rather
 * than the pre-await projection, enforcing revision and ack ordering rules.
 */
export function commitBoardRead(
  queryClient: QueryClient,
  response: UiBoard,
  started: BoardReadTicket,
): UiBoard {
  const state = cacheStateOf(queryClient);
  const current = queryClient.getQueryData<UiBoard>(BOARD_STATE_KEY);
  const sameEpoch = started.epoch === state.commitEpoch;

  let next: UiBoard;
  if (sameEpoch) {
    const allowReplacement = started.revision !== undefined;
    next = nextBoardState(current, response, { allowReplacement });
  } else if (!current) {
    next = response;
  } else if (isUnchangedBoard(response)) {
    next =
      isUnchangedBoard(current) && response.revision > current.revision
        ? response
        : current;
  } else if (isUnchangedBoard(current)) {
    next = response.revision >= current.revision ? response : current;
  } else {
    next = response.revision > current.revision ? response : current;
  }

  if (current !== undefined && next === current) {
    state.lastGuard = { expectedPrev: current, committed: current };
    return current;
  }

  state.commitEpoch++;
  state.lastGuard = { expectedPrev: current, committed: next };
  return next;
}

/**
 * The revisioned board read (Contract 007), shared by every Queue surface: the
 * main surface, the workspace panel and the native settings screen all observe
 * one React Query entry. The retained projection and the last observed store
 * revision live in the query's own data — not in per-hook refs — so a surface
 * that mounts while another surface's fetch is in flight hydrates from the same
 * cached board immediately, and an unchanged four-second refresh transfers only
 * counters, never another complete board.
 */
export function useBoardState(enabled = true) {
  const fetchState = useRpc(api.uiSnapshot);
  const queryClient = useQueryClient();
  const stateQuery = useQuery({
    queryKey: BOARD_STATE_KEY,
    enabled,
    refetchInterval: false,
    staleTime: Infinity,
    queryFn: async (): Promise<UiBoard> => {
      const started = beginBoardRead(queryClient);
      const response = await fetchState(
        started.revision === undefined ? {} : { revision: started.revision },
      );
      return commitBoardRead(queryClient, response, started);
    },
    structuralSharing: (prevData, nextData) => {
      const state = cacheStateOf(queryClient);
      const guard = state.lastGuard;
      if (guard && nextData === guard.committed) {
        state.lastGuard = null;
        if (prevData !== undefined && prevData !== guard.expectedPrev) {
          const previous = api.uiSnapshot.output.safeParse(prevData);
          if (!previous.success) return replaceEqualDeep(prevData, guard.committed);
          const prevBoard = previous.data;
          const nextBoard = guard.committed;
          const strictlyNewer =
            !isUnchangedBoard(nextBoard) &&
            (isUnchangedBoard(prevBoard) ||
              nextBoard.revision > prevBoard.revision);
          return replaceEqualDeep(
            prevData,
            strictlyNewer ? nextBoard : prevBoard,
          );
        }
      }
      return replaceEqualDeep(prevData, nextData);
    },
  });
  const state = boardOf(stateQuery);
  return { stateQuery, state };
}

/** The full board projection a surface renders; the bounded ack never reaches a view. */
export function boardOf(stateQuery: {
  data?: UiBoard;
}): RetainedBoard | undefined {
  const data = stateQuery.data;
  return data && !isUnchangedBoard(data) ? data : undefined;
}

/**
 * The read key for one planning list (task 1030): that domain's own revision, so a run,
 * event or telemetry write never refetches it. A service without per-domain revisions
 * falls back to the board revision; a bounded acknowledgement has neither.
 */
export function domainRevision(
  board: UiBoard | undefined,
  domain: keyof PlanningRevisions,
): number | undefined {
  if (!board || isUnchangedBoard(board)) return undefined;
  return board.planning?.[domain] ?? board.revision;
}
