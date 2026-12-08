import {
  replaceEqualDeep,
  useQuery,
  useQueryClient,
  type QueryClient,
} from "@tanstack/react-query";
import { useRpc } from "./shell";
import * as api from "../shared/board-contracts";
import type { UiBoard } from "../shared/board-contracts";

/** The board projection shared by all observable surfaces. */
export const BOARD_STATE_KEY = ["nucleus", "state"] as const;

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

/**
 * One board read replaces the retained projection when its revision is at least as
 * new, or when server replacement is explicitly allowed.
 */
export function nextBoardState(
  retained: UiBoard | undefined,
  response: UiBoard,
  options: BoardTransitionOptions = {},
): UiBoard {
  if (!retained) return response;
  return options.allowReplacement || response.revision >= retained.revision ? response : retained;
}

/**
 * Snapshot the board revision and cache commit epoch before an async RPC read
 * starts so commit time can detect updates that landed while awaiting.
 */
function beginBoardRead(queryClient: QueryClient): BoardReadTicket {
  const cached = queryClient.getQueryData<UiBoard>(BOARD_STATE_KEY);
  return {
    revision: cached?.revision,
    epoch: cacheStateOf(queryClient).commitEpoch,
  };
}

/**
 * Commit a completed RPC board response against the latest cache state rather
 * than the pre-await projection, enforcing revision ordering rules.
 */
function commitBoardRead(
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
 * The board read shared by every Queue surface: the main surface, the workspace
 * panel and the native settings screen all observe one React Query entry, so a
 * surface that mounts while another surface's fetch is in flight hydrates from
 * the same cached board immediately.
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
      const response = await fetchState({});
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
          const strictlyNewer = nextBoard.revision > prevBoard.revision;
          return replaceEqualDeep(prevData, strictlyNewer ? nextBoard : prevBoard);
        }
      }
      return replaceEqualDeep(prevData, nextData);
    },
  });
  const state = stateQuery.data;
  return { stateQuery, state };
}

/**
 * The read key for one planning list (task 1030): that domain's own revision, so a run,
 * event or telemetry write never refetches it. A service without per-domain revisions
 * falls back to the board revision; a bounded acknowledgement has neither.
 */
