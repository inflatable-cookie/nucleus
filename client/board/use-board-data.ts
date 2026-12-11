import { useMemo, useState } from "react";
import { keepPreviousData, skipToken, useQuery, useQueryClient } from "@tanstack/react-query";
import * as api from "../../shared/board-contracts";
import {
  effectiveSelection,
  planningLaneLeads,
  projectHasRepository,
  scopedProjects,
  type ProjectScope,
} from "../../shared/project-scope";
import { lanePlaces, laneProjects } from "../../shared/lane-finder";
import { useRpc } from "../shell";
import { withDispatchedTask } from "../../shared/pipeline-board";
import { isRustHttpError, rustTaskFactsById, type RustTask } from "../web/rust-board";
import { useRetainedRead } from "../retained-read";
import { errorText } from "../error-text";
import { usePlanningLane } from "../project-scope-controls";
import type { RecordNoticeValue } from "../task/parts";

/** The board's tabs. #866 folded Lanes into Planning; PR #403 removed QA runs. */
export type BoardTab = "queue" | "planning";

/**
 * The board's record reads (leads, decisions and plans). The Rust engine pushes
 * board changes, so each read loads once and stays until it is invalidated.
 */
export function useRecordQueries() {
  const fetchLeadBoard = useRpc(api.leadBoard);
  const fetchDecisions = useRpc(api.decisionList);
  const fetchPlans = useRpc(api.plans);
  // Planning lists read the narrow lead.board projection: card metadata, a bounded
  // preview and the facts the cards show, never full bodies or promoted history.
  // Selection still reads the complete record through lead.get.
  // Task 1030: each planning list keys on its own domain revision, so a run, event or
  // telemetry write never refetches it, and keeps its last result on screen while a new
  // revision loads or a refresh fails (useRetainedRead).
  // The Rust engine pushes board changes, so the lists are read once and kept until invalidated.
  const staleTime = Infinity;
  const leadsFetch = useQuery({
    queryKey: ["nucleus", "leads"],
    queryFn: () => fetchLeadBoard({}),
    enabled: true,
    staleTime,
    placeholderData: keepPreviousData,
  });
  const leadsQuery = {
    ...useRetainedRead(leadsFetch),
    isLoading: leadsFetch.isLoading,
    refetch: leadsFetch.refetch,
  };
  const decisionsFetch = useQuery({
    queryKey: ["nucleus", "decisions"],
    queryFn: () => fetchDecisions({ status: "open" }),
    staleTime,
    placeholderData: keepPreviousData,
  });
  const decisionsQuery = useRetainedRead(decisionsFetch);
  const planFetch = useQuery({
    queryKey: ["nucleus", "plans"],
    queryFn: () => fetchPlans({}),
    enabled: true,
    staleTime,
    placeholderData: keepPreviousData,
  });
  // An expired authorization drops the kept plans: they belong to the lost pairing.
  const planQuery = {
    ...useRetainedRead(planFetch, { retain: !isRustHttpError(planFetch.error, 401) }),
    isLoading: planFetch.isLoading,
    refetch: planFetch.refetch,
  };
  const staleRead = leadsQuery.stale
    ? (["Leads", leadsQuery.stale] as const)
    : decisionsQuery.stale
      ? (["Decisions", decisionsQuery.stale] as const)
      : planQuery.stale
        ? (["Plans", planQuery.stale] as const)
        : null;
  return {
    leadsQuery,
    decisionsQuery,
    planQuery,
    staleRead,
    boardLeads: leadsQuery.data?.cards ?? [],
  };
}
export type RecordQueries = ReturnType<typeof useRecordQueries>;

function needsAttention(task: RustTask): boolean {
  return task.attention === "attention";
}

function pullRequestNumber(url: string | null | undefined): number | null {
  const match = url?.match(/\/pull\/(\d+)(?:$|[/?#])/);
  if (!match) return null;
  const parsed = Number(match[1]);
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : null;
}

/**
 * Why a lane's task counts are not known: the task list is still loading, or its
 * read failed with nothing kept. Absent means the counts come from a read task list,
 * so a zero is a real zero. The plan read carries no counts of its own.
 */
export type LaneCountsUnavailable = "loading" | "error";
/** A lane on the board, with its counts joined from the Rust task list. */
export type BoardLaneView = api.LaneView & { countsUnavailable?: LaneCountsUnavailable };

/**
 * The Planning tab's reads: the projects it lists, the open lane, its document
 * and task list, and the lane's leads.
 */
export function usePlanningData({
  scope,
  projects,
  tab,
  records,
  rustTasks,
  rustTasksError,
  onLeaveLane,
}: {
  scope: ProjectScope;
  projects: api.Project[] | undefined;
  tab: BoardTab;
  records: RecordQueries;
  rustTasks?: RustTask[];
  /** The task list's read failure; with no list kept, lane counts are unavailable rather than zero. */
  rustTasksError?: unknown;
  onLeaveLane: () => void;
}) {
  const fetchLaneDocument = useRpc(api.laneDocumentGet);
  const { planQuery, boardLeads } = records;
  const { lanes, members, taskCounts } = useMemo(() => {
    const countsUnavailable: LaneCountsUnavailable | undefined = rustTasks
      ? undefined
      : rustTasksError
        ? "error"
        : "loading";
    const phases = new Map((rustTasks ?? []).map((task) => [task.identity.id, task.phase]));
    const members = new Map<BoardLaneView, RustTask[]>();
    const taskCounts = new Map<string, { live: number; attention: number }>();
    const lanes = (planQuery.data ?? []).flatMap((plan) => {
      const project = projects?.find((candidate) => candidate.key === plan.project);
      const byLane = new Map<string, RustTask[]>();
      const counts = { live: 0, attention: 0 };
      for (const task of rustTasks ?? []) {
        const origin = task.identity.repository;
        if (!project || !projectHasRepository(project, origin, origin)) continue;
        if (task.phase !== "done" && task.phase !== "cancelled") {
          counts.live++;
          if (needsAttention(task)) counts.attention++;
        }
        for (const key of task.lanes ?? []) {
          const rows = byLane.get(key);
          if (rows) rows.push(task);
          else byLane.set(key, [task]);
        }
      }
      if (rustTasks) taskCounts.set(plan.project, counts);
      return (plan.laneViews ?? []).map((lane) => {
        const rows = byLane.get(lane.key) ?? [];
        const liveByPhase: Record<string, number> = {};
        const live = [];
        const recentOutcomes: api.LaneView["recentOutcomes"] = [];
        for (const task of rows) {
          if (task.phase === "done" || task.phase === "cancelled") {
            const at = task.lifecycle.finishedAtMs;
            const prUrl = task.pullRequest?.url ?? null;
            recentOutcomes.push({
              taskId: task.identity.id,
              title: task.title ?? task.reference ?? task.identity.reference,
              outcome: task.phase,
              finishedAt: at == null ? null : new Date(at).toISOString(),
              prNumber: pullRequestNumber(prUrl),
              prUrl,
            });
          } else {
            live.push(task);
            liveByPhase[task.phase] = (liveByPhase[task.phase] ?? 0) + 1;
          }
        }
        recentOutcomes.sort((a, b) => (b.finishedAt ?? "").localeCompare(a.finishedAt ?? ""));
        const view: BoardLaneView = {
          ...lane,
          ...(lane.runway && {
            runway: {
              ...lane.runway,
              tasks: lane.runway.tasks.map((task) => ({
                ...task,
                phase: phases.get(task.id) ?? task.phase,
              })),
            },
          }),
          liveByPhase,
          attentionCount: live.filter(needsAttention).length,
          terminalCount: recentOutcomes.length,
          recentOutcomes,
          ...(countsUnavailable && { countsUnavailable }),
        };
        if (rustTasks) members.set(view, live);
        return view;
      });
    });
    return { lanes, members, taskCounts };
  }, [planQuery.data, projects, rustTasks, rustTasksError]);
  const planningProjects = effectiveSelection(projects ?? [], scope.projects).length
    ? scopedProjects(projects ?? [], scope.projects)
    : [...(projects ?? [])].sort((a, b) => a.name.localeCompare(b.name));
  const {
    lane: planningLane,
    project: planningLaneProject,
    setLane: setPlanningLane,
    step: planningStep,
    setStep: setPlanningStep,
  } = usePlanningLane(
    scope.projects,
    (project, key) => {
      // An absent or partial project read cannot prove that a lane disappeared.
      const plan = planQuery.data?.find((entry) => entry.project === project);
      if (!plan || !plan.laneViews || plan.laneViewsComplete === false || planQuery.stale)
        return null;
      return plan.laneViews.some((lane) => lane.key === key);
    },
    onLeaveLane,
  );
  const planningLaneRecord = lanes.find(
    (lane) =>
      lane.key === planningLane &&
      Boolean(planningLaneProject) &&
      laneProjects(lane, projects ?? []).some(({ key }) => key === planningLaneProject),
  );
  const planningLaneRef =
    planningLaneProject && planningLaneRecord
      ? { key: planningLane, project: planningLaneProject }
      : null;
  const documentQuery = useQuery({
    queryKey: ["nucleus", "lane-document", planningLaneProject, planningLane],
    queryFn:
      planningLaneProject && planningLane
        ? () => fetchLaneDocument({ project: planningLaneProject, key: planningLane })
        : skipToken,
    enabled: tab === "planning" && Boolean(planningLaneRef),
    refetchInterval: false,
    staleTime: Infinity,
  });
  // The open lane's leads and papercuts come from every project that lists the lane, whatever the
  // chooser shows, so the lane screen's counts are the lane's own (#867). A lane no project lists falls
  // back to the projects in scope, as it did before (#866).
  const planningLaneProjects = planningLaneRecord
    ? lanePlaces(planningLaneRecord, projects ?? [], planQuery.data ?? []).map((place) => place.key)
    : [];
  // Nucleus#2031: lane cards join dispatched facts like the lists do.
  const dispatchedFacts = rustTaskFactsById(rustTasks);
  const planningLeads = planningLaneLeads(
    boardLeads.flatMap((item) => {
      const joined = withDispatchedTask(item, dispatchedFacts);
      return joined ? [joined] : [];
    }),
    planningLane,
    projects ?? [],
    planningLaneProjects.length
      ? planningLaneProjects
      : planningProjects.map((project) => project.key),
  );
  return {
    lanes,
    planningProjects,
    planningLane,
    planningLaneProject,
    planningLaneRef,
    setPlanningLane,
    planningStep,
    setPlanningStep,
    documentQuery,
    planningLaneRecord,
    taskCounts,
    rustLaneTasks: planningLaneRecord && members.get(planningLaneRecord),
    planningLeads,
    fetchLaneDocument,
  };
}

/** The open records an action refreshes once it lands. */
type OpenRecords = {
  recordProject?: string;
  selectedLeadId: string | null;
  openPapercutId: string | null;
  openDecisionId: string | null;
};

/**
 * The board's shared action runner. `act` runs a control, reports a failure as a
 * board error (or, `into: "record"`, as the open record's notice) and refreshes
 * the board and the open records; `leadAct` is the lead screen's variant.
 */
export function useBoardAct({
  recordProject,
  openDecisionId,
  setRecordNotice,
}: OpenRecords & {
  setRecordNotice: (notice: RecordNoticeValue | null) => void;
}) {
  const queryClient = useQueryClient();
  const [error, setError] = useState(""),
    [busy, setBusy] = useState(false);
  async function act(fn: () => Promise<unknown>, into: "board" | "record" = "board") {
    setBusy(true);
    if (into === "board") setError("");
    else setRecordNotice(null);
    try {
      await fn();
      await queryClient.refetchQueries({
        queryKey: ["nucleus", "state"],
        exact: true,
      });
      if (openDecisionId)
        void queryClient.invalidateQueries({
          queryKey: ["nucleus", "decision", openDecisionId, recordProject],
          exact: true,
        });
      await queryClient.invalidateQueries({ queryKey: ["nucleus", "leads"] });
      await queryClient.invalidateQueries({
        queryKey: ["nucleus", "decisions"],
      });
      await queryClient.invalidateQueries({ queryKey: ["nucleus", "plans"] });
      await queryClient.invalidateQueries({
        queryKey: ["nucleus", "lane-document"],
      });
    } catch (error_) {
      const message = errorText(error_);
      if (into === "record") setRecordNotice({ kind: "error", text: message });
      else setError(message);
    } finally {
      setBusy(false);
    }
  }
  /**
   * A lead screen action: it reports its own result or refusal beside the control, so the
   * value comes back to the screen and a failure is rethrown there instead of becoming a
   * board notice. The board and this record are refreshed on success as `act` does.
   */
  async function leadAct<T>(fn: () => Promise<T>): Promise<T> {
    setBusy(true);
    try {
      const value = await fn();
      await queryClient.refetchQueries({
        queryKey: ["nucleus", "state"],
        exact: true,
      });
      await queryClient.invalidateQueries({ queryKey: ["nucleus", "leads"] });
      await queryClient.invalidateQueries({
        queryKey: ["nucleus", "decisions"],
      });
      return value;
    } finally {
      setBusy(false);
    }
  }
  return { act, leadAct, busy, error, setError };
}
export type BoardAct = ReturnType<typeof useBoardAct>["act"];
